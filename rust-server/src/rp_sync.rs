use crate::auth::AuthContext;
use crate::canonical::{canonical, digest, ms_to_iso, now_iso, parse_iso_ms, same, sha256_hex};
use crate::channel_rules::{archive_of, is_removed, non_empty_str, str_field};
use crate::domain::{canonical_api, url_host_with_port, url_origin};
use crate::errors::{redact_error_text, without_secrets, Problem};
use crate::ingest::{record_call, CallFields};
use crate::resources::{
    channel_lifecycle, create_channel, ensure_site, save_credential, update_resource,
};
use crate::store::Store;
use chrono::Utc;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

pub fn rp_identity(auth: &AuthContext) -> Result<Value, Problem> {
    if !matches!(auth.role.as_str(), "rp" | "connector") {
        return Err(Problem::new(403, "需要配对具体实例及用户的酒馆凭据"));
    }
    let Some(instance_id) = auth.scope_str("rpInstanceId").filter(|s| !s.is_empty()) else {
        return Err(Problem::new(403, "需要配对具体实例及用户的酒馆凭据"));
    };
    let Some(user_id) = auth.scope_str("rpUserId").filter(|s| !s.is_empty()) else {
        return Err(Problem::new(403, "需要配对具体实例及用户的酒馆凭据"));
    };
    let Some(source_id) = auth.scope_str("sourceId").filter(|s| !s.is_empty()) else {
        return Err(Problem::new(403, "需要配对具体实例及用户的酒馆凭据"));
    };
    Ok(json!({
        "sourceId": source_id,
        "instanceId": instance_id,
        "userId": user_id,
    }))
}

fn owns(auth: &AuthContext, b: &Value) -> Result<bool, Problem> {
    let ident = rp_identity(auth)?;
    Ok(str_field(&ident, "sourceId") == str_field(b, "sourceId")
        && str_field(&ident, "instanceId") == str_field(b, "instanceId")
        && str_field(&ident, "userId") == str_field(b, "userId"))
}

pub fn bindings(store: &Store, auth: &AuthContext) -> Result<Vec<Value>, Problem> {
    let is_mgr = matches!(auth.role.as_str(), "admin" | "manage" | "read");
    if !is_mgr {
        rp_identity(auth)?;
    }
    let mut out = Vec::new();
    for b in store.list("rpConnection") {
        if is_mgr || owns(auth, &b)? {
            out.push(b);
        }
    }
    Ok(out)
}

pub fn binding_by_native(
    store: &Store,
    auth: &AuthContext,
    native_id: &str,
) -> Result<Value, Problem> {
    bindings(store, auth)?
        .into_iter()
        .find(|b| str_field(b, "nativeConnectionId") == Some(native_id))
        .ok_or_else(|| Problem::new(403, "酒馆连接未授权"))
}

fn fingerprint_of_channel(store: &Store, c: &Value) -> Option<String> {
    non_empty_str(c, "credentialId").and_then(|cid| store.fingerprint_of(cid))
}

fn desired(store: &Store, b: &Value) -> Result<Value, Problem> {
    let c = store.require("channel", str_field(b, "channelId").unwrap_or(""))?;
    let proto = non_empty_str(&c, "protocol").unwrap_or("OpenAI");
    let bu = canonical_api(str_field(&c, "baseUrl").unwrap_or(""), proto)
        .unwrap_or_else(|_| str_field(&c, "baseUrl").unwrap_or("").to_string());
    Ok(json!({
        "name": b.get("name"),
        "baseUrl": bu,
        "protocol": proto,
        "selectedModel": str_field(b, "selectedModel").unwrap_or(""),
        "order": b.get("order").and_then(Value::as_i64).unwrap_or(0),
        "enabled": b.get("enabled").and_then(Value::as_bool) != Some(false),
        "note": str_field(b, "note").unwrap_or(""),
        "credentialFingerprint": fingerprint_of_channel(store, &c),
    }))
}

fn remember_config(store: &mut Store, b: &Value) -> Result<(), Problem> {
    let s = desired(store, b)?;
    let id = digest(&json!([
        b.get("id"),
        s.get("baseUrl"),
        s.get("protocol"),
        s.get("credentialFingerprint"),
    ]));
    if store.get("rpConfig", &id).is_none() {
        store.put(
            "rpConfig",
            json!({
                "id": id,
                "bindingId": b.get("id"),
                "channelId": b.get("channelId"),
                "baseUrl": s.get("baseUrl"),
                "protocol": s.get("protocol"),
                "credentialFingerprint": s.get("credentialFingerprint"),
            }),
        )?;
    }
    Ok(())
}

fn revision(store: &Store, b: &Value) -> Result<String, Problem> {
    let c = store.require("channel", str_field(b, "channelId").unwrap_or(""))?;
    let des = desired(store, b)?;
    Ok(digest(&json!([
        c.get("version"),
        b.get("version"),
        des,
        archive_of(&c, None),
        is_removed(&c),
        c.get("enabled"),
    ])))
}

pub fn view(store: &mut Store, mut b: Value) -> Result<Value, Problem> {
    if b.get("conflict")
        .and_then(|cf| str_field(cf, "reason"))
        == Some("首次接入的共享配置或凭据与中心不同")
    {
        let des = desired(store, &b)?;
        if let Some(local) = b.get("conflict").and_then(|cf| cf.get("local")).cloned() {
            let l_proto = non_empty_str(&local, "protocol").unwrap_or("OpenAI");
            let l_bu = canonical_api(str_field(&local, "baseUrl").unwrap_or(""), l_proto)
                .unwrap_or_default();
            let mut eq_map = local.as_object().cloned().unwrap_or_default();
            eq_map.insert("baseUrl".to_string(), json!(l_bu));
            eq_map.insert(
                "credentialFingerprint".to_string(),
                des.get("credentialFingerprint")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            let l_fp = non_empty_str(&local, "credentialFingerprint");
            let d_fp = non_empty_str(&des, "credentialFingerprint");
            let fp_compatible = l_fp.is_none() || d_fp.is_none() || l_fp == d_fp;
            if same(&Value::Object(eq_map), &des) && fp_compatible {
                let mut bm = b.as_object().cloned().unwrap_or_default();
                bm.insert("conflict".to_string(), Value::Null);
                bm.insert("state".to_string(), json!("waiting"));
                b = store.put("rpConnection", Value::Object(bm))?;
            }
        }
    }

    let c = store.require("channel", str_field(&b, "channelId").unwrap_or(""))?;
    let site = non_empty_str(&c, "siteId").and_then(|sid| store.get("site", sid));
    let des = desired(store, &b)?;
    let rev = revision(store, &b)?;
    let has_conflict = b.get("conflict").is_some_and(|v| !v.is_null());
    let b_state = non_empty_str(&b, "state").unwrap_or("waiting");
    let state = if has_conflict {
        "conflict"
    } else if b_state == "applied"
        && (str_field(&b, "appliedRevision") != Some(rev.as_str())
            || b.get("lastApplied").is_none_or(|la| !same(la, &des)))
    {
        "waiting"
    } else {
        b_state
    };
    let last_call = b.get("lastCallAt").filter(|v| !v.is_null()).cloned();

    let mut out = Map::new();
    out.insert("id".to_string(), b.get("id").cloned().unwrap_or(Value::Null));
    out.insert(
        "sourceId".to_string(),
        b.get("sourceId").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "instanceId".to_string(),
        b.get("instanceId").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "userId".to_string(),
        b.get("userId").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "nativeConnectionId".to_string(),
        b.get("nativeConnectionId").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "channelId".to_string(),
        c.get("id").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "version".to_string(),
        b.get("version").cloned().unwrap_or(json!(1)),
    );
    out.insert(
        "channelVersion".to_string(),
        c.get("version").cloned().unwrap_or(json!(1)),
    );
    if let Some(dm) = des.as_object() {
        for (k, v) in dm {
            out.insert(k.clone(), v.clone());
        }
    }
    out.insert(
        "tags".to_string(),
        c.get("tags")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    out.insert(
        "archiveReasons".to_string(),
        json!(archive_of(&c, site.as_ref())),
    );
    out.insert("removed".to_string(), json!(is_removed(&c)));
    out.insert(
        "channelEnabled".to_string(),
        c.get("enabled").cloned().unwrap_or(json!(false)),
    );
    out.insert(
        "conflict".to_string(),
        b.get("conflict")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert("state".to_string(), json!(state));
    out.insert(
        "lastAppliedAt".to_string(),
        b.get("lastAppliedAt")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "lastCallAt".to_string(),
        last_call.clone().unwrap_or(Value::Null),
    );
    out.insert(
        "lastResolution".to_string(),
        b.get("lastResolution")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "acceptance".to_string(),
        json!(if last_call.is_some() {
            "已采集真实调用"
        } else {
            "待真实调用验收"
        }),
    );
    Ok(Value::Object(out))
}

pub fn list_connections(store: &mut Store, auth: &AuthContext) -> Result<Value, Problem> {
    let bs = bindings(store, auth)?;
    let mut items = Vec::with_capacity(bs.len());
    for b in bs {
        items.push(view(store, b)?);
    }
    let is_mgr = matches!(auth.role.as_str(), "admin" | "manage" | "read");
    let mut unresolved = Vec::new();
    for u in store.list("rpUnresolved") {
        if str_field(&u, "state") == Some("unresolved") && (is_mgr || owns(auth, &u)?) {
            unresolved.push(json!({
                "id": u.get("id"),
                "sourceId": u.get("sourceId"),
                "instanceId": u.get("instanceId"),
                "userId": u.get("userId"),
                "nativeConnectionId": u.get("nativeConnectionId"),
                "error": u.get("error"),
            }));
        }
    }
    Ok(json!({
        "items": items,
        "unresolved": unresolved,
    }))
}

fn once<F>(
    store: &mut Store,
    auth: &AuthContext,
    event_id: &str,
    f: F,
) -> Result<Value, Problem>
where
    F: FnOnce(&mut Store) -> Result<Value, Problem>,
{
    let scope = canonical(&rp_identity(auth)?);
    let existing: Option<String> = store
        .db
        .prepare_cached("SELECT data FROM receipts WHERE source=? AND event_id=?")
        .map_err(Problem::internal)?
        .query_row(params![scope, event_id], |r| r.get(0))
        .optional()
        .map_err(Problem::internal)?;
    if let Some(dstr) = existing {
        return serde_json::from_str(&dstr).map_err(Problem::internal);
    }
    store.transaction(|store| {
        let res = f(store)?;
        let enc = serde_json::to_string(&res).map_err(Problem::internal)?;
        store
            .db
            .prepare_cached("INSERT INTO receipts VALUES(?,?,?)")
            .map_err(Problem::internal)?
            .execute(params![scope, event_id, enc])
            .map_err(Problem::internal)?;
        Ok(res)
    })
}

fn mapped_binding(store: &Store, identity: &Value, native_id: &str) -> Result<Option<Value>, Problem> {
    let key = canonical(&json!([
        identity.get("instanceId"),
        identity.get("userId"),
        native_id,
    ]));
    let src = str_field(identity, "sourceId").unwrap_or("");
    if let Some(rid) = store.ref_get(src, "rpConnection", &key) {
        Ok(Some(store.require("rpConnection", &rid)?))
    } else {
        Ok(None)
    }
}

fn legacy_channel(store: &Store, identity: &Value, native_id: &str) -> Result<Option<Value>, Problem> {
    let inst = str_field(identity, "instanceId").unwrap_or("");
    let user = str_field(identity, "userId").unwrap_or("");
    let src = str_field(identity, "sourceId").unwrap_or("");
    let dev1 = format!("{inst}:{user}");
    let dev2 = format!("{inst}:{user}:native-import");

    let mut matches: HashMap<String, Value> = HashMap::new();
    for c in store.list("channel") {
        let hit = ["nativeCredentialRef", "tavern"].iter().any(|k| {
            c.get(*k).is_some_and(|r| {
                str_field(r, "profileId") == Some(native_id)
                    && str_field(r, "device").is_some_and(|d| d == dev1 || d == dev2)
            })
        });
        if hit {
            if let Some(cid) = non_empty_str(&c, "id") {
                matches.insert(cid.to_string(), c);
            }
        }
    }

    let ext1 = format!("{user}:{native_id}");
    let ext2 = format!("{inst}:{user}:{native_id}");
    let mut stmt = store
        .db
        .prepare_cached("SELECT external_id,id FROM refs WHERE source=? AND kind='channel'")
        .map_err(Problem::internal)?;
    let rows = stmt
        .query_map(params![src], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(Problem::internal)?;
    for (ext, id) in rows.flatten() {
        if ext == ext1 || ext == ext2 {
            if let Some(c) = store.get("channel", &id) {
                matches.insert(id, c);
            }
        }
    }
    if matches.len() > 1 {
        return Err(Problem::new(
            409,
            "原生连接存在多个历史映射，请先处理关联",
        ));
    }
    Ok(matches.into_values().next())
}

pub fn inventory(store: &mut Store, auth: &AuthContext, input: &Value) -> Result<Value, Problem> {
    if auth.role != "rp" || !auth.scope_bool("rpRegistration") {
        return Err(Problem::new(403, "凭据没有登记本实例连接的权限"));
    }
    let event_id = str_field(input, "eventId").unwrap_or("");
    once(store, auth, event_id, |store| {
        let ident = rp_identity(auth)?;
        let src_id = str_field(&ident, "sourceId").unwrap_or("").to_string();
        let inst_id = str_field(&ident, "instanceId").unwrap_or("").to_string();
        let user_id = str_field(&ident, "userId").unwrap_or("").to_string();
        let profiles = input
            .get("profiles")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut items = Vec::new();

        for p in &profiles {
            let native_id = str_field(p, "nativeConnectionId").unwrap_or("");
            let unresolved_id = digest(&json!([src_id, inst_id, user_id, native_id]));
            let snap_opt = p.get("snapshot").filter(|v| !v.is_null());
            if snap_opt.is_none() {
                store.put(
                    "rpUnresolved",
                    json!({
                        "id": unresolved_id,
                        "sourceId": src_id,
                        "instanceId": inst_id,
                        "userId": user_id,
                        "nativeConnectionId": native_id,
                        "state": "unresolved",
                        "error": non_empty_str(p, "error").unwrap_or("连接字段尚未解析"),
                    }),
                )?;
            } else if store.get("rpUnresolved", &unresolved_id).is_some() {
                store.put(
                    "rpUnresolved",
                    json!({
                        "id": unresolved_id,
                        "sourceId": src_id,
                        "instanceId": inst_id,
                        "userId": user_id,
                        "nativeConnectionId": native_id,
                        "state": "resolved",
                    }),
                )?;
            }

            let mut b_opt = mapped_binding(store, &ident, native_id)?;
            if b_opt.is_none() {
                if let Some(snap) = snap_opt {
                    let c = match legacy_channel(store, &ident, native_id)? {
                        Some(existing_c) => existing_c,
                        None => {
                            let bu = str_field(snap, "baseUrl").unwrap_or("");
                            let orig = url_origin(bu).unwrap_or_else(|| bu.to_string());
                            let host = url_host_with_port(bu).unwrap_or_else(|| orig.clone());
                            let site = ensure_site(
                                store,
                                &json!({ "url": orig, "name": host }),
                                &src_id,
                            )?;
                            let account = store.put(
                                "account",
                                json!({
                                    "id": Uuid::new_v4().to_string(),
                                    "siteId": site.get("id"),
                                    "name": format!("酒馆 · {user_id}"),
                                    "enabled": true,
                                    "sources": [src_id],
                                }),
                            )?;
                            create_channel(
                                store,
                                &json!({
                                    "siteId": site.get("id"),
                                    "accountId": account.get("id"),
                                    "name": snap.get("name"),
                                    "baseUrl": bu,
                                    "protocol": snap.get("protocol"),
                                    "usage": "rp",
                                    "enabled": true,
                                    "models": [],
                                    "tags": [],
                                    "mode": "manual",
                                    "recoveryPolicy": { "enabled": false },
                                }),
                            )?
                        }
                    };
                    let mut b = store.put(
                        "rpConnection",
                        json!({
                            "id": Uuid::new_v4().to_string(),
                            "sourceId": src_id,
                            "instanceId": inst_id,
                            "userId": user_id,
                            "nativeConnectionId": native_id,
                            "channelId": c.get("id"),
                            "name": snap.get("name"),
                            "selectedModel": snap.get("selectedModel"),
                            "enabled": snap.get("enabled"),
                            "order": snap.get("order"),
                            "note": snap.get("note"),
                            "localRevision": 0,
                            "nativeSnapshot": snap,
                            "lastApplied": snap,
                            "state": "waiting",
                        }),
                    )?;
                    let ref_key = canonical(&json!([inst_id, user_id, native_id]));
                    store.ref_set(
                        &src_id,
                        "rpConnection",
                        &ref_key,
                        str_field(&b, "id").unwrap_or(""),
                    )?;
                    remember_config(store, &b)?;

                    let des = desired(store, &b)?;
                    let mut comp = snap.as_object().cloned().unwrap_or_default();
                    comp.insert(
                        "credentialFingerprint".to_string(),
                        des.get("credentialFingerprint")
                            .cloned()
                            .unwrap_or(Value::Null),
                    );
                    let s_fp = non_empty_str(snap, "credentialFingerprint");
                    let d_fp = non_empty_str(&des, "credentialFingerprint");
                    let fp_mismatch = s_fp.is_some() && d_fp.is_some() && s_fp != d_fp;
                    if !same(&des, &Value::Object(comp)) || fp_mismatch {
                        let mut bm = b.as_object().cloned().unwrap_or_default();
                        bm.insert("state".to_string(), json!("conflict"));
                        bm.insert(
                            "conflict".to_string(),
                            json!({
                                "local": snap,
                                "center": des,
                                "reason": "首次接入的共享配置或凭据与中心不同",
                            }),
                        );
                        b = store.put("rpConnection", Value::Object(bm))?;
                    }
                    b_opt = Some(b);
                }
            }

            match b_opt {
                Some(b) => items.push(view(store, b)?),
                None => items.push(json!({
                    "nativeConnectionId": native_id,
                    "state": "unresolved",
                    "error": non_empty_str(p, "error").unwrap_or("连接字段尚未解析"),
                })),
            }
        }

        if let Some(rem_arr) = input.get("removedIds").and_then(Value::as_array) {
            for nid_v in rem_arr {
                if let Some(nid) = nid_v.as_str() {
                    if let Some(b) = mapped_binding(store, &ident, nid)? {
                        let bid = str_field(&b, "id").unwrap_or("");
                        let bver = b.get("version").and_then(Value::as_i64).unwrap_or(1);
                        let mut ch = Map::new();
                        ch.insert("nativeRemoved".to_string(), json!(true));
                        ch.insert("enabled".to_string(), json!(false));
                        ch.insert("state".to_string(), json!("applied"));
                        store.update("rpConnection", bid, bver, &ch)?;
                    }
                }
            }
        }

        Ok(json!({
            "eventId": event_id,
            "items": items,
        }))
    })
}

fn make_conflict(
    store: &mut Store,
    b: &Value,
    snapshot: Option<&Value>,
    reason: &str,
) -> Result<Value, Problem> {
    let c = store.require("channel", str_field(b, "channelId").unwrap_or(""))?;
    let des = desired(store, b)?;
    let mut bm = b.as_object().cloned().unwrap_or_default();
    bm.insert("state".to_string(), json!("conflict"));
    bm.insert(
        "conflict".to_string(),
        json!({
            "local": snapshot,
            "center": des,
            "reason": reason,
        }),
    );
    let next = store.put("rpConnection", Value::Object(bm))?;
    let v = view(store, next)?;
    Ok(json!({
        "state": "conflict",
        "connection": v,
        "channelVersion": c.get("version"),
    }))
}

pub fn save(store: &mut Store, auth: &AuthContext, p: &Value) -> Result<Value, Problem> {
    if auth.role != "rp" {
        return Err(Problem::new(403, "需要酒馆保存凭据"));
    }
    let ident = rp_identity(auth)?;
    let src_id = str_field(&ident, "sourceId").unwrap_or("");
    let event_id = str_field(p, "eventId").unwrap_or("");
    let native_id = str_field(p, "nativeConnectionId").unwrap_or("");

    let exists_ev: Option<i64> = store
        .db
        .prepare_cached("SELECT 1 FROM events WHERE id=?")
        .map_err(Problem::internal)?
        .query_row(params![format!("{src_id}:{event_id}")], |r| r.get(0))
        .optional()
        .map_err(Problem::internal)?;
    if exists_ev.is_some() {
        let b = binding_by_native(store, auth, native_id)?;
        return Ok(json!({
            "state": "superseded",
            "connection": view(store, b)?,
        }));
    }

    once(store, auth, event_id, |store| {
        let b = binding_by_native(store, auth, native_id)?;
        let c = store.require("channel", str_field(&b, "channelId").unwrap_or(""))?;
        if b.get("conflict").is_some_and(|v| !v.is_null()) {
            return Ok(json!({
                "state": "conflict",
                "connection": view(store, b)?,
            }));
        }
        let local_rev = p.get("localRevision").and_then(Value::as_i64).unwrap_or(0);
        let prev_rev = b.get("localRevision").and_then(Value::as_i64).unwrap_or(0);
        if local_rev <= prev_rev {
            return Ok(json!({
                "state": "superseded",
                "connection": view(store, b)?,
            }));
        }
        let base_c_ver = p.get("baseChannelVersion").and_then(Value::as_i64).unwrap_or(0);
        let base_b_ver = p.get("baseBindingVersion").and_then(Value::as_i64).unwrap_or(0);
        let c_ver = c.get("version").and_then(Value::as_i64).unwrap_or(1);
        let b_ver = b.get("version").and_then(Value::as_i64).unwrap_or(1);
        let snap = p.get("snapshot").cloned().unwrap_or_else(|| json!({}));

        if c_ver != base_c_ver || b_ver != base_b_ver {
            return make_conflict(store, &b, Some(&snap), "两端基线版本不同");
        }
        remember_config(store, &b)?;

        let s_proto = non_empty_str(&snap, "protocol").unwrap_or("OpenAI");
        let s_bu = canonical_api(str_field(&snap, "baseUrl").unwrap_or(""), s_proto)
            .map_err(|e| Problem::new(400, e))?;
        let c_proto = non_empty_str(&c, "protocol").unwrap_or("OpenAI");
        let c_bu = canonical_api(str_field(&c, "baseUrl").unwrap_or(""), c_proto)
            .unwrap_or_default();

        if s_bu != c_bu || s_proto != c_proto {
            let cid = str_field(&c, "id").unwrap_or("");
            let mut ch = Map::new();
            ch.insert("baseUrl".to_string(), json!(s_bu));
            ch.insert("protocol".to_string(), json!(s_proto));
            update_resource(store, "channel", cid, c_ver, &ch)?;
        }

        let bid = str_field(&b, "id").unwrap_or("");
        let mut b_ch = Map::new();
        for k in ["name", "selectedModel", "enabled", "order", "note"] {
            if let Some(v) = snap.get(k) {
                b_ch.insert(k.to_string(), v.clone());
            }
        }
        b_ch.insert("localRevision".to_string(), json!(local_rev));
        b_ch.insert("nativeSnapshot".to_string(), snap.clone());
        b_ch.insert("lastApplied".to_string(), snap);
        b_ch.insert("state".to_string(), json!("applied"));
        b_ch.insert("lastAppliedAt".to_string(), json!(now_iso()));
        let updated = store.update("rpConnection", bid, b_ver, &b_ch)?;
        let rev = revision(store, &updated)?;
        let mut bm = updated.as_object().cloned().unwrap_or_default();
        bm.insert("appliedRevision".to_string(), json!(rev));
        let next = store.put("rpConnection", Value::Object(bm))?;
        remember_config(store, &next)?;
        Ok(json!({
            "state": "applied",
            "connection": view(store, next)?,
        }))
    })
}

pub fn credentials(store: &mut Store, auth: &AuthContext, p: &Value) -> Result<Value, Problem> {
    if auth.role != "rp" {
        return Err(Problem::new(403, "需要酒馆凭据交付权限"));
    }
    let event_id = str_field(p, "eventId").unwrap_or("");
    let native_id = str_field(p, "nativeConnectionId").unwrap_or("");
    let cred = str_field(p, "credential").unwrap_or("");

    once(store, auth, event_id, |store| {
        let b = binding_by_native(store, auth, native_id)?;
        let c = store.require("channel", str_field(&b, "channelId").unwrap_or(""))?;
        let fp = sha256_hex(cred.as_bytes());
        if b.get("conflict").is_some_and(|v| !v.is_null()) {
            return Ok(json!({
                "state": "conflict",
                "connection": view(store, b)?,
            }));
        }
        if fingerprint_of_channel(store, &c).as_deref() == Some(fp.as_str()) {
            return Ok(json!({
                "state": "applied",
                "connection": view(store, b)?,
            }));
        }
        let base_c_ver = p.get("baseChannelVersion").and_then(Value::as_i64).unwrap_or(0);
        let base_b_ver = p.get("baseBindingVersion").and_then(Value::as_i64).unwrap_or(0);
        let c_ver = c.get("version").and_then(Value::as_i64).unwrap_or(1);
        let b_ver = b.get("version").and_then(Value::as_i64).unwrap_or(1);
        if c_ver != base_c_ver || b_ver != base_b_ver {
            return make_conflict(store, &b, b.get("nativeSnapshot"), "凭据基线版本不同");
        }
        remember_config(store, &b)?;
        let cid = str_field(&c, "id").unwrap_or("");
        save_credential(store, cid, c_ver, cred)?;

        let mut ns = b
            .get("nativeSnapshot")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        ns.insert("credentialFingerprint".to_string(), json!(fp));
        let mut la = b
            .get("lastApplied")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        la.insert("credentialFingerprint".to_string(), json!(fp));

        let mut bm = b.as_object().cloned().unwrap_or_default();
        bm.insert("nativeSnapshot".to_string(), Value::Object(ns));
        bm.insert("lastApplied".to_string(), Value::Object(la));
        if str_field(&b, "state") == Some("applied") {
            let rev = revision(store, &b)?;
            bm.insert("appliedRevision".to_string(), json!(rev));
        }
        let next = store.put("rpConnection", Value::Object(bm))?;
        remember_config(store, &next)?;
        Ok(json!({
            "state": "applied",
            "connection": view(store, next)?,
        }))
    })
}

pub fn edit(
    store: &mut Store,
    auth: &AuthContext,
    binding_id: &str,
    p: &Value,
) -> Result<Value, Problem> {
    if !matches!(auth.role.as_str(), "admin" | "manage") {
        return Err(Problem::new(403, "需要管理权限"));
    }
    let b = store.require("rpConnection", binding_id)?;
    let c = store.require("channel", str_field(&b, "channelId").unwrap_or(""))?;
    let b_ver = b.get("version").and_then(Value::as_i64).unwrap_or(1);
    let c_ver = c.get("version").and_then(Value::as_i64).unwrap_or(1);
    let req_ver = p.get("version").and_then(Value::as_i64).unwrap_or(0);
    let req_c_ver = p.get("channelVersion").and_then(Value::as_i64).unwrap_or(0);

    if b_ver != req_ver || c_ver != req_c_ver {
        return Err(Problem::with_code(
            409,
            "配置版本已变化，请刷新",
            Some(json!({
                "currentVersion": b_ver,
                "channelVersion": c_ver,
            })),
            "version_conflict",
        ));
    }

    store.transaction(|store| {
        remember_config(store, &b)?;
        let resolve_opt = non_empty_str(p, "resolve");
        let mut binding_patch = p
            .get("binding")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut channel_patch = p
            .get("channel")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        if resolve_opt == Some("local") {
            if let Some(local) = b.get("conflict").and_then(|cf| cf.get("local")) {
                if !local.is_null() {
                    for k in ["name", "selectedModel", "order", "enabled", "note"] {
                        if let Some(v) = local.get(k) {
                            binding_patch.insert(k.to_string(), v.clone());
                        }
                    }
                    channel_patch.clear();
                    if let Some(bu) = local.get("baseUrl") {
                        channel_patch.insert("baseUrl".to_string(), bu.clone());
                    }
                    if let Some(pr) = local.get("protocol") {
                        channel_patch.insert("protocol".to_string(), pr.clone());
                    }
                }
            }
        }

        if !channel_patch.is_empty() {
            let cid = str_field(&c, "id").unwrap_or("");
            update_resource(store, "channel", cid, c_ver, &channel_patch)?;
        }

        binding_patch.insert("conflict".to_string(), Value::Null);
        binding_patch.insert("state".to_string(), json!("waiting"));
        if let Some(res_choice) = resolve_opt {
            let la = b
                .get("conflict")
                .and_then(|cf| cf.get("local"))
                .filter(|v| !v.is_null())
                .or_else(|| b.get("lastApplied"))
                .cloned()
                .unwrap_or(Value::Null);
            binding_patch.insert("lastApplied".to_string(), la);
            binding_patch.insert("lastResolution".to_string(), json!(res_choice));
        }
        binding_patch.insert("forceApply".to_string(), json!(resolve_opt.is_some()));

        let next = store.update("rpConnection", binding_id, b_ver, &binding_patch)?;
        view(store, next)
    })
}

pub fn archive(store: &mut Store, auth: &AuthContext, input: &Value) -> Result<Value, Problem> {
    if auth.role != "rp" {
        return Err(Problem::new(403, "需要酒馆归档权限"));
    }
    let native_id = str_field(input, "nativeConnectionId").unwrap_or("");
    let b = binding_by_native(store, auth, native_id)?;
    let c = store.require("channel", str_field(&b, "channelId").unwrap_or(""))?;
    let c_ver = c.get("version").and_then(Value::as_i64).unwrap_or(1);
    let req_c_ver = input
        .get("channelVersion")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if c_ver != req_c_ver {
        return Err(Problem::with_code(
            409,
            "归档前渠道已更新，请刷新",
            Some(json!({ "channelVersion": c_ver })),
            "version_conflict",
        ));
    }
    if is_removed(&c) {
        return Err(Problem::new(409, "永久移除的连接保持移除"));
    }
    let cid = str_field(&c, "id").unwrap_or("");
    let reason = str_field(input, "reason");
    let note = str_field(input, "note").or(Some(""));
    channel_lifecycle(store, cid, c_ver, "archive", reason, note, Some(false))?;
    view(store, b)
}

pub fn claim(store: &mut Store, auth: &AuthContext) -> Result<Value, Problem> {
    if auth.role != "connector" || auth.scope_str("target") != Some("sillytavern") {
        return Err(Problem::new(403, "需要酒馆执行凭据"));
    }
    let bs = bindings(store, auth)?;
    let now_ms = Utc::now().timestamp_millis();
    let mut items = Vec::new();

    for b in bs {
        if b.get("nativeRemoved").and_then(Value::as_bool) == Some(true)
            || b.get("conflict").is_some_and(|v| !v.is_null())
        {
            continue;
        }
        let cid = str_field(&b, "channelId").unwrap_or("").to_string();
        let bid = str_field(&b, "id").unwrap_or("").to_string();
        let c = store.require("channel", &cid)?;
        let rev = revision(store, &b)?;
        let des = desired(store, &b)?;
        if str_field(&b, "state") == Some("applied")
            && str_field(&b, "appliedRevision") == Some(rev.as_str())
            && b.get("lastApplied").is_some_and(|la| same(la, &des))
        {
            continue;
        }
        remember_config(store, &b)?;

        let job_id = format!("rp:{bid}:{rev}");
        if let Some(existing_j) = store.get("rpDelivery", &job_id) {
            if str_field(&existing_j, "state") == Some("applied")
                || non_empty_str(&existing_j, "leaseUntil")
                    .and_then(parse_iso_ms)
                    .is_some_and(|ms| ms > now_ms)
                || non_empty_str(&existing_j, "retryAt")
                    .and_then(parse_iso_ms)
                    .is_some_and(|ms| ms > now_ms)
            {
                continue;
            }
        }
        let lease = Uuid::new_v4().to_string();
        let lease_until = ms_to_iso(now_ms + 120_000);
        let j = store.put(
            "rpDelivery",
            json!({
                "id": job_id,
                "bindingId": bid,
                "channelId": cid,
                "revision": rev,
                "lease": lease,
                "leaseUntil": lease_until,
                "state": "running",
            }),
        )?;

        let cred = match non_empty_str(&c, "credentialId") {
            Some(cr_id) => store.reveal(cr_id)?,
            None => None,
        };
        let force = b.get("forceApply").and_then(Value::as_bool).unwrap_or(false);
        let expected = b.get("lastApplied").cloned().unwrap_or(Value::Null);
        let mut payload = view(store, b)?.as_object().cloned().unwrap_or_default();
        payload.insert(
            "credential".to_string(),
            cred.map(Value::String).unwrap_or(Value::Null),
        );
        payload.insert("switchCurrent".to_string(), json!(false));

        items.push(json!({
            "id": j.get("id"),
            "lease": lease,
            "revision": rev,
            "subject": cid,
            "expected": expected,
            "payload": Value::Object(payload),
            "force": force,
        }));
        if items.len() >= 20 {
            break;
        }
    }
    Ok(json!({ "items": items }))
}

pub fn receipt(store: &mut Store, auth: &AuthContext, p: &Value) -> Result<Value, Problem> {
    let jid = str_field(p, "id").unwrap_or("");
    let j = store.require("rpDelivery", jid)?;
    let bid = str_field(&j, "bindingId").unwrap_or("");
    let b = store.require("rpConnection", bid)?;

    if auth.role != "connector"
        || auth.scope_str("target") != Some("sillytavern")
        || !owns(auth, &b)?
    {
        return Err(Problem::new(403, "无权回执"));
    }
    if str_field(&j, "lease") != str_field(p, "lease") {
        return Err(Problem::new(409, "任务租约已变化，请重新领取"));
    }
    let j_state = str_field(&j, "state").unwrap_or("");
    if j_state != "running" {
        return Ok(json!({
            "acknowledged": true,
            "id": jid,
            "state": j_state,
        }));
    }

    let snapshot = p
        .get("snapshot")
        .map(without_secrets)
        .unwrap_or(Value::Null);
    let reason = non_empty_str(p, "reason").map(redact_error_text);
    let p_state = str_field(p, "state").unwrap_or("");
    let des = desired(store, &b)?;

    if p_state == "applied" {
        let cur_rev = revision(store, &b)?;
        if str_field(&j, "revision") != Some(cur_rev.as_str()) || !same(&snapshot, &des) {
            return Err(Problem::new(409, "回读配置与任务版本不同"));
        }
    }

    let retry_at = ms_to_iso(Utc::now().timestamp_millis() + 30_000);
    let mut jm = j.as_object().cloned().unwrap_or_default();
    jm.insert("state".to_string(), json!(p_state));
    jm.insert("leaseUntil".to_string(), Value::Null);
    jm.insert("retryAt".to_string(), json!(retry_at));
    if let Some(rsn) = &reason {
        jm.insert("reason".to_string(), json!(rsn));
    }
    store.put("rpDelivery", Value::Object(jm))?;

    let mut bm = b.as_object().cloned().unwrap_or_default();
    bm.insert("state".to_string(), json!(p_state));
    bm.insert("forceApply".to_string(), json!(false));
    if p_state == "applied" {
        bm.insert("lastApplied".to_string(), snapshot.clone());
        bm.insert("nativeSnapshot".to_string(), snapshot);
        bm.insert("lastAppliedAt".to_string(), json!(now_iso()));
        if let Some(j_rev) = j.get("revision") {
            bm.insert("appliedRevision".to_string(), j_rev.clone());
        }
    } else if p_state == "conflict" {
        bm.insert(
            "conflict".to_string(),
            json!({
                "local": snapshot,
                "center": des,
                "reason": reason.as_deref().unwrap_or("酒馆配置已改变"),
            }),
        );
    }
    store.put("rpConnection", Value::Object(bm))?;

    Ok(json!({
        "acknowledged": true,
        "id": jid,
        "state": p_state,
    }))
}

pub fn calls(store: &mut Store, auth: &AuthContext, input: &Value) -> Result<Value, Problem> {
    if auth.role != "rp" {
        return Err(Problem::new(403, "需要酒馆调用凭据"));
    }
    let ident = rp_identity(auth)?;
    let src_id = str_field(&ident, "sourceId").unwrap_or("").to_string();
    let inst_id = str_field(&ident, "instanceId").unwrap_or("");
    let user_id = str_field(&ident, "userId").unwrap_or("");
    let device = format!("{inst_id}:{user_id}");
    let bs = bindings(store, auth)?;
    let events = input
        .get("events")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    store.transaction(|store| {
        let mut acknowledged_ids = Vec::new();
        let rp_configs = store.list("rpConfig");
        let mut remembered_bids = HashSet::new();

        for e in &events {
            let ev_id = str_field(e, "eventId").unwrap_or("");
            let source_id = format!("{device}:{ev_id}");
            let old_row: Option<(String, String)> = store
                .db
                .prepare_cached("SELECT channel_id,result FROM calls WHERE source=? AND source_id=?")
                .map_err(Problem::internal)?
                .query_row(params![src_id, source_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()
                .map_err(Problem::internal)?;

            if let Some((_, ref old_res)) = old_row {
                if old_res != "pending" {
                    acknowledged_ids.push(Value::String(ev_id.to_string()));
                    continue;
                }
            }

            let prof_id = non_empty_str(e, "profileId");
            let b_opt = prof_id.and_then(|pid| {
                bs.iter()
                    .find(|b| str_field(b, "nativeConnectionId") == Some(pid))
            });
            if let Some(b) = b_opt {
                if let Some(bid) = non_empty_str(b, "id") {
                    if remembered_bids.insert(bid.to_string()) {
                        remember_config(store, b)?;
                    }
                }
            }

            let all_configs = if !remembered_bids.is_empty() {
                store.list("rpConfig")
            } else {
                rp_configs.clone()
            };

            let proof_cid: Option<String> = b_opt.and_then(|b| {
                if e.get("credentialVerified").and_then(Value::as_bool) == Some(false) {
                    return None;
                }
                let e_bu = non_empty_str(e, "baseUrl")?;
                let e_pr = non_empty_str(e, "protocol")?;
                let e_fp = non_empty_str(e, "credentialFingerprint");
                let bid = str_field(b, "id")?;
                let norm_e_bu = canonical_api(e_bu, e_pr).ok()?;
                all_configs
                    .iter()
                    .find(|p| {
                        let p_pr = str_field(p, "protocol").unwrap_or("");
                        let p_bu = str_field(p, "baseUrl").unwrap_or("");
                        str_field(p, "bindingId") == Some(bid)
                            && p_pr == e_pr
                            && non_empty_str(p, "credentialFingerprint") == e_fp
                            && canonical_api(p_bu, p_pr).ok().as_deref() == Some(norm_e_bu.as_str())
                    })
                    .and_then(|p| non_empty_str(p, "channelId").map(String::from))
            });

            let old_cid = old_row
                .and_then(|(cid, _)| if cid.is_empty() { None } else { Some(cid) });
            let channel_id = old_cid.or(proof_cid);
            let res = str_field(e, "result").unwrap_or("unknown");
            let summary = if channel_id.is_none() {
                Some("未能核实请求地址、协议与凭据归属；未推测最终上游".to_string())
            } else if res == "unknown" {
                Some("未采集到明确生成终态".to_string())
            } else {
                None
            };

            record_call(
                store,
                &src_id,
                &source_id,
                channel_id.as_deref(),
                str_field(e, "model").unwrap_or(""),
                str_field(e, "occurredAt").unwrap_or(""),
                res,
                &CallFields {
                    error_type: non_empty_str(e, "errorType").map(String::from),
                    latency_ms: e.get("latency").and_then(Value::as_f64),
                    ttft_ms: e.get("ttft").and_then(Value::as_f64),
                    request_id: Some(ev_id.to_string()),
                    upstream_channel: prof_id.map(String::from),
                    application: Some(format!("酒馆 · {device}")),
                    is_stream: e.get("isStream").and_then(Value::as_bool).map(i64::from),
                    stream_status: non_empty_str(e, "streamStatus").map(String::from),
                    input_tokens: e.get("inputTokens").and_then(Value::as_i64),
                    output_tokens: e.get("outputTokens").and_then(Value::as_i64),
                    token_basis: non_empty_str(e, "tokenBasis").map(String::from),
                    origin: Some("live".to_string()),
                    summary,
                    ..Default::default()
                },
            )?;

            if let (Some(b), Some(_)) = (b_opt, &channel_id) {
                if res != "pending" {
                    let bid = str_field(b, "id").unwrap_or("");
                    let cur_b = store.require("rpConnection", bid)?;
                    let mut bm = cur_b.as_object().cloned().unwrap_or_default();
                    bm.insert(
                        "lastCallAt".to_string(),
                        e.get("occurredAt").cloned().unwrap_or(Value::Null),
                    );
                    store.put("rpConnection", Value::Object(bm))?;
                }
            }
            acknowledged_ids.push(Value::String(ev_id.to_string()));
        }

        store.set_setting("received:sillytavernCalls", &json!(now_iso()))?;
        Ok(json!({ "acknowledgedIds": acknowledged_ids }))
    })
}

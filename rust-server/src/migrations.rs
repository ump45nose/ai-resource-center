use crate::canonical::now_iso;
use crate::channel_rules::{
    capabilities_of, is_removed, is_truthy, legacy_tags, non_empty_str, seed_hub_keys, str_field,
    usage_of,
};
use crate::errors::Problem;
use crate::store::Store;
use serde_json::{json, Value};

pub fn run_startup_migrations(store: &mut Store) -> Result<(), Problem> {
    migrate_channels(store)?;
    migrate_usage(store)?;
    migrate_hub_keys(store)?;
    ensure_all_api_hub_source(store)?;
    Ok(())
}

pub fn migrate_usage(store: &mut Store) -> Result<(), Problem> {
    let key = "migration:channel-usage-v1";
    if store.setting(key).is_some() {
        return Ok(());
    }
    store.transaction(|store| {
        for c in store.list("channel") {
            let usage = usage_of(&c);
            let mut map = c.as_object().cloned().unwrap_or_default();
            map.insert("usage".to_string(), Value::String(usage.to_string()));
            store.put("channel", Value::Object(map))?;
        }
        store.set_setting(key, &json!({ "at": now_iso() }))?;
        Ok(())
    })
}

pub fn migrate_channels(store: &mut Store) -> Result<(), Problem> {
    let key = "migration:channel-tags-v1";
    store.transaction(|store| {
        for site in store.list("site") {
            if is_truthy(site.get("websiteObservation")) || site.get("siteDown").is_none() {
                continue;
            }
            let site_down = site.get("siteDown").and_then(Value::as_bool).unwrap_or(false);
            let observed_at = site
                .get("reachabilityObservedAt")
                .cloned()
                .unwrap_or(Value::Null);
            let mut map = site.as_object().cloned().unwrap_or_default();
            map.insert(
                "websiteObservation".to_string(),
                json!({
                    "status": if site_down { "unreachable" } else { "reachable" },
                    "observedAt": observed_at,
                    "source": "legacy",
                }),
            );
            store.put("site", Value::Object(map))?;
        }
        if store.setting(key).is_some() {
            return Ok(());
        }
        let mut channels_count = 0i64;
        let mut failed_count = 0i64;
        let mut removed_count = 0i64;
        let mut tagged_count = 0i64;

        for c in store.list("channel") {
            let tags: Vec<String> = match c.get("tags").and_then(Value::as_array) {
                Some(arr) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect(),
                None => legacy_tags(&c),
            };
            let availability = str_field(&c, "availability").unwrap_or("");
            let existing_state = c.get("management").and_then(|m| non_empty_str(m, "state"));
            let state = if is_removed(&c) {
                "removed".to_string()
            } else if let Some(st) = existing_state {
                st.to_string()
            } else if availability.contains("维护") || availability.contains("调用") {
                "maintenance".to_string()
            } else if availability.contains("网站") {
                "closed".to_string()
            } else {
                "active".to_string()
            };

            let legacy_cat = non_empty_str(&c, "legacyCategory")
                .or_else(|| non_empty_str(&c, "category"))
                .unwrap_or("general")
                .to_string();
            let caps = capabilities_of(&c);
            let mut mgmt = c
                .get("management")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            mgmt.insert("state".to_string(), Value::String(state));

            let tag_history = match c.get("tagHistory") {
                Some(v) if !v.is_null() => v.clone(),
                _ if !tags.is_empty() => json!([{
                    "tags": tags,
                    "source": "旧分组迁移",
                    "at": now_iso(),
                }]),
                _ => json!([]),
            };

            let removed = is_removed(&c);
            let has_avail = non_empty_str(&c, "availability").is_some();
            channels_count += 1;
            if has_avail && !removed {
                failed_count += 1;
            }
            if removed {
                removed_count += 1;
            }
            if !tags.is_empty() {
                tagged_count += 1;
            }

            let mut map = c.as_object().cloned().unwrap_or_default();
            map.insert("legacyCategory".to_string(), Value::String(legacy_cat));
            map.insert("tags".to_string(), json!(tags));
            map.insert("capabilities".to_string(), json!(caps));
            map.insert("management".to_string(), Value::Object(mgmt));
            map.insert("tagHistory".to_string(), tag_history);
            store.put("channel", Value::Object(map))?;
        }

        let sources = store
            .setting("sources")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let migrated_sources: Vec<Value> = sources
            .into_iter()
            .map(|s| {
                let mut m = s.as_object().cloned().unwrap_or_default();
                if let Some(ver_str) = m.get("version").and_then(Value::as_str).map(String::from) {
                    m.insert("platformVersion".to_string(), Value::String(ver_str));
                    m.insert("version".to_string(), json!(1));
                } else {
                    let v = m
                        .get("version")
                        .and_then(Value::as_i64)
                        .filter(|&n| n > 0)
                        .unwrap_or(1);
                    m.insert("version".to_string(), json!(v));
                }
                let kind = m.get("kind").and_then(Value::as_str).unwrap_or("");
                if kind == "cpa" {
                    m.insert("enabled".to_string(), json!(false));
                    m.insert("syncEnabled".to_string(), json!(false));
                } else if kind == "newapi" {
                    let sync_en = m
                        .get("syncEnabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let inv_min = m
                        .get("inventoryMinutes")
                        .and_then(Value::as_i64)
                        .filter(|&n| n > 0)
                        .unwrap_or(10);
                    let calls_min = m
                        .get("callsMinutes")
                        .and_then(Value::as_i64)
                        .filter(|&n| n > 0)
                        .unwrap_or(1);
                    m.insert("syncEnabled".to_string(), json!(sync_en));
                    m.insert("inventoryMinutes".to_string(), json!(inv_min));
                    m.insert("callsMinutes".to_string(), json!(calls_min));
                }
                Value::Object(m)
            })
            .collect();
        store.set_setting("sources", &Value::Array(migrated_sources))?;
        store.set_setting(
            key,
            &json!({
                "channels": channels_count,
                "failed": failed_count,
                "removed": removed_count,
                "tagged": tagged_count,
                "at": now_iso(),
            }),
        )?;
        Ok(())
    })
}

pub fn migrate_hub_keys(store: &mut Store) -> Result<(), Problem> {
    if store.setting("migration:hub-account-keys-v1").is_some() {
        return Ok(());
    }
    store.transaction(seed_hub_keys)
}

pub fn ensure_all_api_hub_source(store: &mut Store) -> Result<(), Problem> {
    let mut existing = store
        .setting("sources")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let present = existing
        .iter()
        .any(|s| str_field(s, "id") == Some("all-api-hub"));
    if !present {
        existing.push(json!({
            "id": "all-api-hub",
            "name": "All API Hub",
            "kind": "all-api-hub",
            "url": null,
            "enabled": true,
            "version": 1,
        }));
        store.set_setting("sources", &Value::Array(existing))?;
    }
    Ok(())
}

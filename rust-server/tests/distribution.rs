mod common;

use ai_resource_center_server::auth::issue_token;
use ai_resource_center_server::canonical::{canonical, digest, same, sha256_hex};
use ai_resource_center_server::channel_rules::{channel_type, header_override, new_api_type};
use ai_resource_center_server::gateway::gw_stage;
use ai_resource_center_server::resources::{create_channel, update_resource};
use ai_resource_center_server::sources::{get_source, save_source, source_inventory, update_source};
use ai_resource_center_server::upstream::{
    distribution_confirm, distribution_preview, distribution_reconcile, distribution_resolve,
    distribution_tick,
};
use common::TestFixture;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::atomic::Ordering;

fn setup_newapi_source(f: &TestFixture) -> String {
    let mut store = f.app.state.store.lock().unwrap();
    let mut dm = Map::new();
    dm.insert("name".to_string(), json!("Gateway"));
    dm.insert("kind".to_string(), json!("newapi"));
    dm.insert("url".to_string(), json!("https://gateway.test"));
    let src = save_source(&mut store, &dm, None, None).unwrap();
    let sid = src["id"].as_str().unwrap().to_string();
    let cid = store.secret("gateway-admin", None).unwrap();
    let mut ch = Map::new();
    ch.insert("credentialId".to_string(), json!(cid));
    update_source(&mut store, &sid, &ch).unwrap();
    sid
}

async fn adopt_target(f: &TestFixture, target: &str) {
    let prev = distribution_preview(&f.app.state.store, f.app.state.fetcher.as_ref(), target)
        .await
        .unwrap();
    let pid = prev["previewId"].as_str().unwrap();
    let mut store = f.app.state.store.lock().unwrap();
    distribution_confirm(&mut store, target, pid, None).unwrap();
}

async fn run_dist_tick(f: &TestFixture) {
    f.app
        .state
        .dist_last_tick_ms
        .store(0, Ordering::SeqCst);
    distribution_tick(
        &f.app.state.store,
        f.app.state.fetcher.as_ref(),
        true,
        &f.app.state.dist_running,
        &f.app.state.dist_last_tick_ms,
    )
    .await
    .unwrap();
}

#[test]
fn canonical_digest_and_newapi_channel_helpers() {
    let sample = json!({
        "b": 1,
        "a": { "d": [3, { "y": null, "x": [{ "q": 1, "p": 2 }] }], "c": "é" }
    });
    let enc = canonical(&sample);
    assert_eq!(enc, r#"{"a":{"c":"é","d":[3,{"x":[{"p":2,"q":1}],"y":null}]},"b":1}"#);
    assert_eq!(digest(&sample), sha256_hex(enc.as_bytes()));
    assert!(same(&json!({ "a": 1, "b": [2] }), &json!({ "b": [2], "a": 1 })));
    assert!(!same(&json!({ "a": null }), &json!({})));

    assert_eq!(
        ["OpenAI", "OpenAI Responses", "Anthropic", "Gemini"].map(|p| new_api_type(Some(p))),
        [1, 1, 14, 24]
    );
    assert_eq!(channel_type(Some("OpenAI"), Some(&json!({ "type": 25 }))), 25);
    assert_eq!(channel_type(Some("Gemini"), Some(&json!({ "type": 1 }))), 24);
    assert_eq!(channel_type(Some("Anthropic"), None), 14);
    assert_eq!(
        header_override(&[
            json!({ "name": "x-a", "value": "1" }),
            json!({ "name": "x-b", "value": "2" }),
        ]),
        r#"{"x-a":"1","x-b":"2"}"#
    );
    assert_eq!(header_override(&[]), "{}");
}

#[tokio::test]
async fn newapi_distribution_image_aliases_and_conflict_adopt() {
    let f = TestFixture::new();
    let src_id = setup_newapi_source(&f);
    let cid = f.channel["id"].as_str().unwrap().to_string();

    let models = vec![
        "gpt-image-2",
        "gpt-image-2.5",
        "gemini-3-pro-image-preview",
        "gemini-3-pro",
        "grok-imagine-image",
        "grok-imagine-image-2.0",
        "grok-4.7",
    ];
    {
        let mut store = f.app.state.store.lock().unwrap();
        let mut ch = store.require("channel", &cid).unwrap();
        ch["protocol"] = json!("Gemini");
        ch["nativePassthrough"] = json!(true);
        ch["models"] = json!(models);
        store.put("channel", ch).unwrap();
    }

    adopt_target(&f, "newapi").await;
    run_dist_tick(&f).await;

    let (job_id, rem_id) = {
        let store = f.app.state.store.lock().unwrap();
        let job = store
            .list("delivery")
            .into_iter()
            .find(|j| j["target"] == "newapi")
            .unwrap();
        assert_eq!(job["state"], "applied", "{}", job);
        let link = store.require("targetLink", &format!("newapi:{cid}")).unwrap();
        (
            job["id"].as_str().unwrap().to_string(),
            link["remoteId"].as_i64().unwrap(),
        )
    };

    let remote = f.net.remote.lock().unwrap().get(&rem_id).cloned().unwrap();
    assert_eq!(remote["type"], 24);
    assert_eq!(remote["tag"], format!("arc-managed-{cid}"));
    assert_eq!(remote["setting"], r#"{"pass_through_body_enabled":true}"#);
    let mapping: Value = serde_json::from_str(remote["model_mapping"].as_str().unwrap()).unwrap();
    assert_eq!(
        mapping,
        json!({
            "gpt": "gpt-image-2.5",
            "gemini": "gemini-3-pro-image-preview",
            "grok": "grok-imagine-image-2.0"
        })
    );
    let rem_models: HashSet<String> = remote["models"]
        .as_str()
        .unwrap()
        .split(',')
        .map(String::from)
        .collect();
    for expected in ["gpt", "gemini", "grok", "gpt-image-2.5"] {
        assert!(rem_models.contains(expected));
    }

    // External New API edit -> inventory detects conflict -> resolve("target") adopts it
    f.net
        .remote
        .lock()
        .unwrap()
        .get_mut(&rem_id)
        .unwrap()["name"] = json!("Edited in New API");
    let src_val = {
        let store = f.app.state.store.lock().unwrap();
        get_source(&store, &src_id).unwrap()
    };
    source_inventory(&f.app.state.store, f.app.state.fetcher.as_ref(), &src_val)
        .await
        .unwrap();
    {
        let store = f.app.state.store.lock().unwrap();
        assert_eq!(store.require("delivery", &job_id).unwrap()["state"], "conflict");
    }
    let resolved = distribution_resolve(
        &f.app.state.store,
        f.app.state.fetcher.as_ref(),
        &job_id,
        "target",
    )
    .await
    .unwrap();
    assert_eq!(resolved, json!({ "resolved": true }));
    {
        let store = f.app.state.store.lock().unwrap();
        assert_eq!(store.require("channel", &cid).unwrap()["name"], "Edited in New API");
        let link = store.require("targetLink", &format!("newapi:{cid}")).unwrap();
        assert_eq!(link["state"], "applied");
        assert_eq!(store.require("delivery", &job_id).unwrap()["state"], "superseded");
    }
}

#[tokio::test]
async fn newapi_removes_obsolete_image_aliases_and_preserves_custom_mappings() {
    let f = TestFixture::new();
    setup_newapi_source(&f);
    let cid = f.channel["id"].as_str().unwrap().to_string();
    {
        let mut store = f.app.state.store.lock().unwrap();
        let mut ch = store.require("channel", &cid).unwrap();
        ch["models"] = json!(["gpt-image-2.5", "gpt-4.1"]);
        store.put("channel", ch).unwrap();
    }
    adopt_target(&f, "newapi").await;
    run_dist_tick(&f).await;

    let rem_id = {
        let store = f.app.state.store.lock().unwrap();
        store
            .require("targetLink", &format!("newapi:{cid}"))
            .unwrap()["remoteId"]
            .as_i64()
            .unwrap()
    };
    {
        let mut rem_map = f.net.remote.lock().unwrap();
        rem_map.get_mut(&rem_id).unwrap()["model_mapping"] =
            json!(r#"{"gpt":"gpt-image-2.5","custom":"gpt-4.1"}"#);
    }
    {
        let mut store = f.app.state.store.lock().unwrap();
        let mut link = store.require("targetLink", &format!("newapi:{cid}")).unwrap();
        link["snapshot"]["model_mapping"] = json!(r#"{"gpt":"gpt-image-2.5","custom":"gpt-4.1"}"#);
        store.put("targetLink", link).unwrap();

        let mut ch = store.require("channel", &cid).unwrap();
        ch["models"] = json!(["gpt-4.1"]);
        store.put("channel", ch).unwrap();
        distribution_reconcile(&mut store, Some("newapi")).unwrap();
    }
    run_dist_tick(&f).await;
    let updated_rem = f.net.remote.lock().unwrap().get(&rem_id).cloned().unwrap();
    assert_eq!(updated_rem["models"], "gpt-4.1");
    let updated_mapping: Value =
        serde_json::from_str(updated_rem["model_mapping"].as_str().unwrap()).unwrap();
    assert_eq!(updated_mapping, json!({ "custom": "gpt-4.1" }));
}

#[tokio::test]
async fn gateway_staging_types_and_connector_secret_stripping() {
    let f = TestFixture::new();
    setup_newapi_source(&f);

    // 1. Gateway stages OpenAI (1), Anthropic (14), Gemini (24) & updates type on protocol change
    let mut staged_types = Vec::new();
    let mut openai_cid = String::new();
    let mut openai_oid = String::new();
    let mut openai_gw_id = 0i64;

    for (proto, extra) in [
        ("OpenAI", json!({})),
        ("Anthropic", json!({})),
        (
            "Gemini",
            json!({
                "nativePassthrough": true,
                "headers": [{ "name": "x-trace", "value": "on" }]
            }),
        ),
    ] {
        let ch = {
            let mut store = f.app.state.store.lock().unwrap();
            let mut base = json!({
                "siteId": f.site["id"],
                "accountId": f.account["id"],
                "name": proto,
                "baseUrl": "https://upstream.test/v1",
                "protocol": proto,
                "models": ["model-A"],
                "enabled": true
            });
            if let Some(em) = extra.as_object() {
                for (k, v) in em {
                    base[k] = v.clone();
                }
            }
            let mut created = create_channel(&mut store, &base).unwrap();
            let sec = store.secret(&format!("sk-{proto}"), None).unwrap();
            created["credentialId"] = json!(sec);
            store.put("channel", created).unwrap()
        };
        let cid = ch["id"].as_str().unwrap().to_string();
        let oid = format!("{cid}:model-A");
        let off = gw_stage(
            &f.app.state.store,
            f.app.state.fetcher.as_ref(),
            true,
            &json!({ "id": oid, "channelId": cid, "modelId": "model-A" }),
            false,
        )
        .await
        .unwrap();
        let gw_id = off["gateway"]["channelId"].as_i64().unwrap();
        let rem = f.net.remote.lock().unwrap().get(&gw_id).cloned().unwrap();
        staged_types.push(rem["type"].as_i64().unwrap());
        if proto == "Gemini" {
            assert_eq!(rem["header_override"], r#"{"x-trace":"on"}"#);
            assert_eq!(rem["setting"], r#"{"pass_through_body_enabled":true}"#);
        }
        if proto == "OpenAI" {
            openai_cid = cid;
            openai_oid = oid;
            openai_gw_id = gw_id;
        }
    }
    assert_eq!(staged_types, vec![1, 14, 24]);

    let cur_off = {
        let mut store = f.app.state.store.lock().unwrap();
        let ver = store.require("channel", &openai_cid).unwrap()["version"]
            .as_i64()
            .unwrap();
        let mut patch = Map::new();
        patch.insert("protocol".to_string(), json!("Gemini"));
        update_resource(&mut store, "channel", &openai_cid, ver, &patch).unwrap();
        store.require("offering", &openai_oid).unwrap()
    };
    gw_stage(&f.app.state.store, f.app.state.fetcher.as_ref(), true, &cur_off, false)
        .await
        .unwrap();
    assert_eq!(
        f.net.remote.lock().unwrap().get(&openai_gw_id).unwrap()["type"],
        24
    );

    // 2. Connector & RP receipts never persist plaintext secrets
    let (rp_cid, tavern_tok, rp_reg_tok, rp_conn_tok) = {
        let mut store = f.app.state.store.lock().unwrap();
        let mut ch = store.require("channel", f.channel["id"].as_str().unwrap()).unwrap();
        ch["usage"] = json!("rp");
        ch["category"] = json!("rp");
        let ch = store.put("channel", ch).unwrap();
        let cid = ch["id"].as_str().unwrap().to_string();
        let t_tok = issue_token(
            &mut store,
            "connector",
            &json!({ "target": "sillytavern", "sourceId": "sillytavern", "channelIds": [cid] }),
            None,
        )
        .unwrap();
        let reg_tok = issue_token(
            &mut store,
            "rp",
            &json!({
                "sourceId": "sillytavern",
                "rpInstanceId": "inst",
                "rpUserId": "usr",
                "rpRegistration": true
            }),
            None,
        )
        .unwrap();
        let conn_tok = issue_token(
            &mut store,
            "connector",
            &json!({
                "sourceId": "sillytavern",
                "rpInstanceId": "inst",
                "rpUserId": "usr",
                "target": "sillytavern"
            }),
            None,
        )
        .unwrap();
        (cid, t_tok, reg_tok, conn_tok)
    };

    adopt_target(&f, "sillytavern").await;
    let claim_res = f
        .call("GET", "/api/v2/connector/jobs", None, Some(&tavern_tok))
        .await;
    assert_eq!(claim_res.status, 200);
    let job = &claim_res.json()["items"][0];
    assert_eq!(job["payload"]["credential"], "sk-fixture-private");

    let rcpt_res = f
        .call(
            "POST",
            "/api/v2/connector/receipts",
            Some(json!({
                "id": job["id"],
                "lease": job["lease"],
                "state": "applied",
                "remoteId": "profile-1",
                "snapshot": {
                    "name": "Channel",
                    "baseUrl": "https://upstream.test/v1",
                    "protocol": "OpenAI",
                    "models": ["model-A"],
                    "enabled": true,
                    "order": 0,
                    "credentialFingerprint": job["payload"]["credentialFingerprint"],
                    "credential": "sk-fixture-private",
                    "key": "sk-echoed-key",
                    "apiKey": "sk-api-key",
                    "headers": [{ "name": "x-relay-auth", "value": "header-secret" }],
                    "Authorization": "Bearer sk-bearer",
                    "nested": { "token": "nested-token", "password": "nested-password", "keep": 1 }
                }
            })),
            Some(&tavern_tok),
        )
        .await;
    assert_eq!(rcpt_res.status, 200, "{}", rcpt_res.body);

    // RP v2 inventory + connector receipt secret stripping
    let inv = f
        .call(
            "POST",
            "/api/v2/rp/inventory",
            Some(json!({
                "eventId": "rp-inv-1",
                "profiles": [{
                    "nativeConnectionId": "native-1",
                    "snapshot": {
                        "name": "RP",
                        "baseUrl": "https://rp.test",
                        "protocol": "OpenAI",
                        "selectedModel": "",
                        "order": 0,
                        "enabled": true,
                        "note": "",
                        "credentialFingerprint": null
                    }
                }]
            })),
            Some(&rp_reg_tok),
        )
        .await;
    assert_eq!(inv.status, 200, "{}", inv.body);

    let rp_jobs = f
        .call("GET", "/api/v2/connector/jobs", None, Some(&rp_conn_tok))
        .await
        .json();
    let rp_job = &rp_jobs["items"][0];
    let rp_rcpt = f
        .call(
            "POST",
            "/api/v2/connector/receipts",
            Some(json!({
                "id": rp_job["id"],
                "lease": rp_job["lease"],
                "state": "applied",
                "snapshot": {
                    "name": "RP",
                    "baseUrl": "https://rp.test",
                    "protocol": "OpenAI",
                    "selectedModel": "",
                    "order": 0,
                    "enabled": true,
                    "note": "",
                    "credentialFingerprint": null,
                    "credential": "sk-rp-secret",
                    "headers": { "x-relay-auth": "rp-header-secret" }
                }
            })),
            Some(&rp_conn_tok),
        )
        .await;
    assert_eq!(rp_rcpt.status, 200, "{}", rp_rcpt.body);

    let store = f.app.state.store.lock().unwrap();
    let mut stmt = store.db.prepare("SELECT data FROM entities").unwrap();
    let all_entities: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .flatten()
        .collect();
    let joined = all_entities.join("\n");
    for secret in [
        "sk-fixture-private",
        "sk-echoed-key",
        "sk-api-key",
        "header-secret",
        "sk-bearer",
        "nested-token",
        "nested-password",
        "sk-rp-secret",
        "rp-header-secret",
    ] {
        assert!(!joined.contains(secret), "secret leaked: {secret}");
    }
    let link = store
        .require("targetLink", &format!("sillytavern:{rp_cid}"))
        .unwrap();
    assert_eq!(link["snapshot"]["nested"], json!({ "keep": 1 }));
}

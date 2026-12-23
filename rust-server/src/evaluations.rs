use crate::canonical::{ms_to_iso, now_iso, parse_iso_ms};
use crate::channel_rules::{
    channel_headers, gateway_block, is_truthy, non_empty_str, smoke_supported, str_field,
    string_vec, task_block, VerificationTask,
};
use crate::domain::{day_key, day_key_iso, error_label, error_type};
use crate::errors::{redact_error_text, Problem};
use crate::fetcher::{Fetcher, HttpRequest};
use crate::gateway::{
    gw_apply, gw_evidence, gw_inference, gw_pause_evaluation, gw_refresh_grades, gw_revoke,
    op_start, op_update,
};
use crate::ingest::has_bookmark_work;
use crate::policy_health::{
    auto_managed, auto_scope, entitlement, maintenance_status, observe_task_health, policies,
    reconcile_checkin_archives, review_managed, verified,
};
use crate::resources::{eligible, pool_candidates};
use crate::scans::{run_scan, scan_candidates};
use crate::sources::{source_check, source_preview, source_sync};
use crate::store::Store;
use crate::upstream;
use chrono::Utc;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};

// --- Evaluations (evaluations.mjs) ---

pub fn eval_offering(
    store: &mut Store,
    channel_id: &str,
    model_id: &str,
) -> Result<Value, Problem> {
    let c = store.require("channel", channel_id)?;
    if !eligible(store, &c, false) {
        return Err(Problem::new(
            400,
            "禁止测活、媒体或禁止使用的资源不参加文字任务验证",
        ));
    }
    let oid = format!("{channel_id}:{model_id}");
    if let Some(old) = store.get("offering", &oid) {
        return Ok(old);
    }
    if !string_vec(c.get("models")).iter().any(|m| m == model_id) {
        return Err(Problem::new(400, "模型未在该渠道目录或已选模型中"));
    }
    store.put(
        "offering",
        json!({
            "id": oid,
            "channelId": channel_id,
            "modelId": model_id,
            "capabilityClass": "unclassified",
        }),
    )
}

pub fn eval_task(store: &Store, task_ref: &Value) -> Result<Value, Problem> {
    let src = str_field(task_ref, "source").unwrap_or("");
    let id = str_field(task_ref, "id").unwrap_or("");
    store
        .list("task")
        .into_iter()
        .find(|t| str_field(t, "source") == Some(src) && str_field(t, "externalId") == Some(id))
        .ok_or_else(|| Problem::new(404, "任务未在调度层目录中上报"))
}

pub fn eval_complete(
    store: &mut Store,
    offering: &Value,
    mut verification: Value,
) -> Result<Value, Problem> {
    let oid = str_field(offering, "id").unwrap_or("");
    let cid = str_field(offering, "channelId").unwrap_or("");
    let channel = store.require("channel", cid)?;
    let cur_o = store.require("offering", oid)?;
    let previous = cur_o.get("verification").filter(|v| v.is_object());

    let c_conn = channel
        .get("connectionVersion")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let prev_conn = previous
        .and_then(|p| p.get("connectionVersion"))
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let same_ver = prev_conn == c_conn;
    let is_passed = str_field(&verification, "result") == Some("success")
        && str_field(&verification, "quality") == Some("passed");

    let p = policies(store);
    let req_stable = p
        .get("unstableSuccesses")
        .and_then(Value::as_i64)
        .filter(|&n| n > 0)
        .unwrap_or(3);
    if let Some(vm) = verification.as_object_mut() {
        if vm.get("stableSamples").is_none_or(Value::is_null) {
            let prev_samples = if same_ver {
                previous
                    .and_then(|pr| pr.get("stableSamples"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
            } else {
                0
            };
            let samples = if is_passed { prev_samples + 1 } else { 0 };
            vm.insert("stableSamples".to_string(), json!(samples));
        }
        vm.insert("requiredStableSamples".to_string(), json!(req_stable));
    }

    let mut om = cur_o.as_object().cloned().unwrap_or_default();
    om.insert("verification".to_string(), verification.clone());
    if is_passed {
        om.insert("lastPassedVerification".to_string(), verification.clone());
        if let Some(cc) = non_empty_str(&verification, "capabilityClass") {
            om.insert("capabilityClass".to_string(), json!(cc));
        }
    }
    let saved = store.put("offering", Value::Object(om))?;

    observe_task_health(store, &saved, &verification)?;
    upstream::distribution_reconcile(store, Some("newapi"))?;
    maint_pilot_verified(store, &saved, &verification)?;

    let p_after = policies(store);
    let auto_apply = p_after.get("autoApply").and_then(Value::as_bool) == Some(true);
    if auto_apply {
        gw_refresh_grades(store)?;
    }

    let fresh_c = store.require("channel", cid)?;
    let apply_state = saved.get("apply").and_then(|a| str_field(a, "state"));
    let should_apply = (verified(&saved, &fresh_c)
        || (apply_state == Some("synced")
            && is_truthy(saved.get("lastPassedVerification"))
            && str_field(&verification, "result") == Some("failure")))
        && saved.get("autoManaged").and_then(Value::as_bool) != Some(false)
        && apply_state != Some("conflict")
        && auto_managed(store, &fresh_c)
        && auto_apply;

    if should_apply {
        let ref_key = non_empty_str(&verification, "operationId")
            .or_else(|| non_empty_str(&verification, "runId"))
            .unwrap_or("");
        let op = op_start(
            store,
            "apply",
            &json!({
                "requestId": format!("verified:{ref_key}"),
                "offeringId": oid,
                "automatic": true,
            }),
        )?;
        let mut sm = saved.as_object().cloned().unwrap_or_default();
        sm.insert(
            "applyOperationId".to_string(),
            op.get("id").cloned().unwrap_or(Value::Null),
        );
        return Ok(Value::Object(sm));
    }
    Ok(saved)
}

pub async fn eval_run<F>(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    allow_writes: bool,
    input: &Value,
    mut progress: F,
    operation_id: &str,
) -> Result<Value, Problem>
where
    F: FnMut(Map<String, Value>),
{
    let prep = {
        let mut store = store_mutex.lock().unwrap();
        let cid = str_field(input, "channelId").unwrap_or("");
        let mid = str_field(input, "modelId").unwrap_or("");
        if input.get("automatic").and_then(Value::as_bool) == Some(true) {
            let c = store.require("channel", cid)?;
            if !auto_managed(&store, &c) {
                let mut ch = Map::new();
                ch.insert("state".to_string(), json!("cancelled"));
                ch.insert(
                    "stage".to_string(),
                    json!("自动维护已关闭或渠道改为人工管理，未发起验证"),
                );
                drop(store);
                progress(ch);
                return Ok(json!({ "skipped": true }));
            }
        }
        let budget = maint_budget(&store);
        let max_eval = policies(&store)
            .get("maxEvaluationsPerDay")
            .and_then(Value::as_i64)
            .unwrap_or(20);
        if budget.get("used").and_then(Value::as_i64).unwrap_or(0) > max_eval {
            let mut ch = Map::new();
            ch.insert("state".to_string(), json!("cancelled"));
            ch.insert(
                "stage".to_string(),
                json!("今日验证预算已用完，未发起调用"),
            );
            drop(store);
            progress(ch);
            return Ok(json!({ "skipped": true }));
        }

        let o = eval_offering(&mut store, cid, mid)?;
        let c = store.require("channel", str_field(&o, "channelId").unwrap_or(""))?;
        let acct = non_empty_str(&c, "accountId").and_then(|aid| store.get("account", aid));
        let rights = entitlement(acct.as_ref(), Utc::now());
        if rights.get("available").and_then(Value::as_bool) != Some(true) {
            return Err(Problem::new(
                409,
                string_vec(rights.get("reasons")).join("、"),
            ));
        }

        if let Some(task_ref) = input.get("taskRef").filter(|v| v.is_object()) {
            if let Some(bid) = non_empty_str(input, "bindingId") {
                let binding = store.require("binding", bid)?;
                if is_truthy(binding.get("poolId")) {
                    return Err(Problem::new(
                        409,
                        "任务已绑定渠道池，在正常运行时按优先级选型，不固定单个模型",
                    ));
                }
                let b_en = binding.get("enabled").and_then(Value::as_bool) == Some(true);
                let b_cid_ok = str_field(&binding, "channelId") == str_field(&c, "id");
                let b_ref = binding.get("taskRef");
                let ref_ok = b_ref.and_then(|r| str_field(r, "source"))
                    == str_field(task_ref, "source")
                    && b_ref.and_then(|r| str_field(r, "id")) == str_field(task_ref, "id");
                let disc = binding
                    .get("discoverNewModels")
                    .and_then(Value::as_bool)
                    == Some(true);
                let mid_ok = disc || str_field(&binding, "modelId") == str_field(&o, "modelId");
                if !b_en || !b_cid_ok || !ref_ok || !mid_ok {
                    return Err(Problem::new(
                        409,
                        "验证绑定与本次渠道、模型或任务不一致",
                    ));
                }
            }
            let task = eval_task(&store, task_ref)?;
            if let Some(blk) = task_block(&c, &task) {
                return Err(Problem::new(409, blk));
            }
            if task.get("enabled").and_then(Value::as_bool) == Some(false) {
                return Err(Problem::new(409, "原任务处于暂停状态，不会恢复执行"));
            }
            if task.get("supportsRunConfig").and_then(Value::as_bool) != Some(true)
                || task.get("supportsResult").and_then(Value::as_bool) != Some(true)
            {
                return Err(Problem::new(409, "任务需要适配单次模型配置和结果回执"));
            }
            if str_field(input, "executionMode") == Some("preview")
                && task.get("supportsPreview").and_then(Value::as_bool) == Some(false)
            {
                return Err(Problem::new(
                    409,
                    "该任务仅在正常定时运行时验证，不额外执行业务操作",
                ));
            }
            let mut ch = Map::new();
            ch.insert("state".to_string(), json!("waiting"));
            ch.insert(
                "stage".to_string(),
                json!(if str_field(input, "executionMode") == Some("preview") {
                    "等待 cron 草稿预览"
                } else {
                    "等待选定 cron 的正常执行"
                }),
            );
            ch.insert("taskRef".to_string(), task_ref.clone());
            drop(store);
            progress(ch);
            return Ok(Value::Null);
        }

        let p = policies(&store);
        if p.get("smokeEnabled").and_then(Value::as_bool) != Some(true) {
            return Err(Problem::new(
                409,
                "请绑定真实 cron，或先明确启用小任务验证",
            ));
        }
        let task = VerificationTask::generate(&c);
        if let Some(blk) = task_block(&c, &task.as_task_json()) {
            return Err(Problem::new(409, blk));
        }
        if !smoke_supported(&c) {
            return Err(Problem::new(
                409,
                "此调用方式使用对应客户端任务验证，不使用通用小任务",
            ));
        }
        if non_empty_str(&c, "credentialId").is_none() {
            return Err(Problem::new(409, "缺少上游推理 key"));
        }
        let max_tokens = p.get("smokeMaxTokens").and_then(Value::as_i64).unwrap_or(1024);
        let conn_ver = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
        (o, c, task, max_tokens, conn_ver)
    };

    let (o, c, task, smoke_max_tokens, connection_version) = prep;
    let oid = str_field(&o, "id").unwrap_or("").to_string();
    let cid = str_field(&c, "id").unwrap_or("").to_string();
    let mid = str_field(&o, "modelId").unwrap_or("").to_string();

    {
        let mut ch = Map::new();
        ch.insert(
            "stage".to_string(),
            json!("通过固定 New API 渠道执行小任务"),
        );
        progress(ch);
    }

    let started_ms = Utc::now().timestamp_millis();
    let attempt: Result<Value, Problem> = async {
        let config = gw_inference(
            store_mutex,
            fetcher,
            allow_writes,
            &o,
            operation_id,
            "evaluation",
        )
        .await?;
        let base_url = str_field(&config, "baseUrl").unwrap_or("");
        let api_key = str_field(&config, "apiKey").unwrap_or("");
        let cfg_model = str_field(&config, "modelId").unwrap_or("");
        let body_str = serde_json::to_string(&json!({
            "model": cfg_model,
            "messages": [{ "role": "user", "content": task.prompt }],
            "max_tokens": smoke_max_tokens,
            "stream": false,
        }))
        .map_err(Problem::internal)?;

        let resp = fetcher
            .fetch(HttpRequest {
                url: format!("{base_url}/chat/completions"),
                method: "POST".to_string(),
                headers: vec![
                    ("Content-Type".to_string(), "application/json".to_string()),
                    ("Authorization".to_string(), format!("Bearer {api_key}")),
                ],
                body: Some(body_str),
                follow_redirects: false,
                timeout_ms: 120_000,
            })
            .await
            .map_err(|e| Problem::new(502, redact_error_text(&e.message)))?;

        let data: Value = serde_json::from_str(&resp.body).unwrap_or_else(|_| json!({}));
        let content_opt = data
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|ch| ch.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str);

        let evidence = if resp.is_ok() {
            let cur_o = {
                let store = store_mutex.lock().unwrap();
                store.require("offering", &oid)?
            };
            Some(gw_evidence(store_mutex, fetcher, operation_id, &cur_o).await?)
        } else {
            None
        };

        let accepted = resp.is_ok()
            && evidence
                .as_ref()
                .is_some_and(|ev| {
                    ev.get("matched").and_then(Value::as_bool) == Some(true)
                        && ev.get("successful").and_then(Value::as_bool) == Some(true)
                })
            && content_opt.is_some_and(|txt| task.accept(txt));

        let err_ty = if resp.is_ok() {
            None
        } else {
            let err_txt = data
                .get("error")
                .and_then(|e| non_empty_str(e, "message"))
                .map(String::from)
                .unwrap_or_else(|| resp.body.chars().take(300).collect());
            Some(error_type(&err_txt, resp.status))
        };

        let reason = if accepted {
            "小任务返回满足验收条件".to_string()
        } else if resp.is_ok() {
            "返回内容未通过小任务验收".to_string()
        } else {
            format!(
                "{}（HTTP {}）",
                error_label(err_ty.unwrap_or("upstream")),
                resp.status
            )
        };

        Ok(json!({
            "result": if accepted { "success" } else { "failure" },
            "quality": if accepted { "passed" } else { "failed" },
            "reason": reason,
            "errorType": err_ty,
            "httpStatus": resp.status,
            "requestId": data.get("id").cloned().unwrap_or(Value::Null),
            "latencyMs": Utc::now().timestamp_millis() - started_ms,
            "taskId": task.id,
            "method": "small_task",
            "operationId": operation_id,
            "at": now_iso(),
            "connectionVersion": connection_version,
            "capabilityClass": "unclassified",
        }))
    }
    .await;

    let mut verification = match attempt {
        Ok(v) => v,
        Err(err) => json!({
            "result": "unconfirmed",
            "quality": "unknown",
            "reason": err.formatted_message(),
            "method": "small_task",
            "taskId": task.id,
            "operationId": operation_id,
            "at": now_iso(),
            "connectionVersion": connection_version,
        }),
    };

    {
        let mut store = store_mutex.lock().unwrap();
        let current = store.require("channel", &cid)?;
        let cur_conn = current
            .get("connectionVersion")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        if cur_conn != connection_version || !eligible(&store, &current, false) {
            if let Some(vm) = verification.as_object_mut() {
                vm.insert("result".to_string(), json!("unconfirmed"));
                vm.insert(
                    "reason".to_string(),
                    json!("连接或管理规则已变化，未采用这次结果"),
                );
            }
        }
        eval_complete(&mut store, &o, verification.clone())?;
    }

    let _ = gw_pause_evaluation(store_mutex, fetcher, &oid).await;
    if gw_revoke(store_mutex, fetcher, operation_id).await.is_err() {
        let mut store = store_mutex.lock().unwrap();
        let ident_id = format!("evaluation:{operation_id}");
        if let Some(ident) = store.get("identity", &ident_id) {
            let mut im = ident.as_object().cloned().unwrap_or_default();
            im.insert("cleanupPending".to_string(), json!(true));
            let _ = store.put("identity", Value::Object(im));
        }
    }

    let passed = str_field(&verification, "result") == Some("success");
    let mut out = verification.as_object().cloned().unwrap_or_default();
    out.insert("channelId".to_string(), json!(cid));
    out.insert("modelId".to_string(), json!(mid));
    out.insert("passed".to_string(), json!(passed));
    Ok(Value::Object(out))
}

pub fn eval_work(store: &Store, source: &str) -> Result<Value, Problem> {
    let ops = store.list_operations_where(
        "AND json_extract(data,'$.kind')='evaluate' AND json_extract(data,'$.state') IN ('waiting','running') ORDER BY rowid",
        &[],
    );
    let mut items = Vec::new();
    for op in ops {
        let Some(inp) = op.get("input") else {
            continue;
        };
        if str_field(inp, "executionMode") != Some("preview") {
            continue;
        }
        if inp.get("taskRef").and_then(|tr| str_field(tr, "source")) != Some(source) {
            continue;
        }
        if inp.get("automatic").and_then(Value::as_bool) == Some(true) {
            let cid = str_field(inp, "channelId").unwrap_or("");
            let c = store.require("channel", cid)?;
            if !auto_managed(store, &c) {
                continue;
            }
        }
        let op_id = str_field(&op, "id").unwrap_or("");
        let mut row = Map::new();
        row.insert("operationId".to_string(), json!(op_id));
        row.insert("runId".to_string(), json!(format!("evaluation-{op_id}")));
        row.insert(
            "taskId".to_string(),
            inp.get("taskRef")
                .and_then(|tr| tr.get("id"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        if let Some(bid) = inp.get("bindingId").filter(|v| !v.is_null()) {
            row.insert("bindingId".to_string(), bid.clone());
        }
        row.insert("executionMode".to_string(), json!("preview"));
        items.push(Value::Object(row));
    }
    Ok(json!({ "items": items }))
}

pub async fn eval_prepare(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    allow_writes: bool,
    preparing_map: &Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    input: &Value,
    source: &str,
) -> Result<Value, Problem> {
    let in_run_id = str_field(input, "runId").unwrap_or("");
    let key = format!("{source}:{in_run_id}");
    let run_lock = {
        let mut map = preparing_map.lock().unwrap();
        Arc::clone(
            map.entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    };
    let _guard = run_lock.lock().await;
    let res = eval_prepare_once(store_mutex, fetcher, allow_writes, input, source).await;
    {
        let mut map = preparing_map.lock().unwrap();
        if let Some(entry) = map.get(&key) {
            if Arc::strong_count(entry) <= 2 {
                map.remove(&key);
            }
        }
    }
    res
}

async fn eval_prepare_once(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    allow_writes: bool,
    input: &Value,
    source: &str,
) -> Result<Value, Problem> {
    let in_task_id = str_field(input, "taskId").unwrap_or("");
    let in_run_id = str_field(input, "runId").unwrap_or("");
    let in_binding_id = non_empty_str(input, "bindingId");
    let execution_mode = non_empty_str(input, "executionMode").unwrap_or("scheduled");
    let excluded_offerings = string_vec(input.get("excludedOfferings"));

    let prep_info = {
        let mut store = store_mutex.lock().unwrap();
        let task = eval_task(&store, &json!({ "source": source, "id": in_task_id }))?;
        if task.get("enabled").and_then(Value::as_bool) == Some(false)
            || task.get("supportsRunConfig").and_then(Value::as_bool) != Some(true)
            || (execution_mode == "preview"
                && task.get("supportsPreview").and_then(Value::as_bool) == Some(false))
            || (execution_mode == "scheduled"
                && task
                    .get("supportsScheduledRunConfig")
                    .and_then(Value::as_bool)
                    == Some(false))
        {
            return Ok(json!({
                "state": "not_applicable",
                "reason": "任务暂停或尚不支持本次执行模式的单次配置",
            }));
        }

        let run_full_id = format!("{source}:{in_run_id}");
        let run_opt = store.get("run", &run_full_id);
        if let Some(ref run) = run_opt {
            let r_mode = non_empty_str(run, "executionMode").unwrap_or("scheduled");
            if r_mode != execution_mode
                || (in_binding_id.is_some() && non_empty_str(run, "bindingId") != in_binding_id)
            {
                return Err(Problem::new(409, "同一运行标识不能改变绑定或执行模式"));
            }
            if str_field(run, "taskId") != Some(in_task_id) {
                return Err(Problem::new(409, "同一个 runId 不能用于另一项任务"));
            }
            if non_empty_str(run, "completedAt").is_some() {
                return Ok(json!({
                    "state": "completed",
                    "runId": in_run_id,
                }));
            }
        }

        let waiting_ops = store.list_operations_where(
            "AND json_extract(data,'$.kind')='evaluate' AND json_extract(data,'$.state')='waiting' ORDER BY rowid",
            &[],
        );
        let mut pending = waiting_ops.into_iter().find(|op| {
            if non_empty_str(op, "claimedRunId").is_some() {
                return false;
            }
            let Some(inp) = op.get("input") else {
                return false;
            };
            let op_mode = non_empty_str(inp, "executionMode").unwrap_or("scheduled");
            op_mode == execution_mode
                && (in_binding_id.is_none() || non_empty_str(inp, "bindingId") == in_binding_id)
                && inp.get("taskRef").and_then(|tr| str_field(tr, "source")) == Some(source)
                && inp.get("taskRef").and_then(|tr| str_field(tr, "id")) == Some(in_task_id)
        });

        let binding = store.list("binding").into_iter().find(|b| {
            b.get("enabled").and_then(Value::as_bool) == Some(true)
                && (in_binding_id.is_none() || str_field(b, "id") == in_binding_id)
                && (execution_mode == "preview"
                    || b.get("validationOnly").and_then(Value::as_bool) != Some(true))
                && b.get("taskRef").and_then(|tr| str_field(tr, "source")) == Some(source)
                && b.get("taskRef").and_then(|tr| str_field(tr, "id")) == Some(in_task_id)
        });

        if in_binding_id.is_some() && binding.is_none() && run_opt.is_none() {
            return Err(Problem::new(409, "绑定已停用或不属于本次任务"));
        }

        let has_pool = run_opt
            .as_ref()
            .and_then(|r| non_empty_str(r, "poolId"))
            .is_some()
            || binding
                .as_ref()
                .and_then(|b| non_empty_str(b, "poolId"))
                .is_some();

        if !has_pool {
            if let Some(ref pend) = pending {
                let inp = pend.get("input").cloned().unwrap_or_else(|| json!({}));
                if inp.get("automatic").and_then(Value::as_bool) == Some(true) {
                    let c = store.require("channel", str_field(&inp, "channelId").unwrap_or(""))?;
                    if !auto_managed(&store, &c) {
                        return Ok(json!({
                            "state": "not_applicable",
                            "reason": "该渠道已退出自动维护",
                        }));
                    }
                }
            }
        }

        if run_opt.is_none() && pending.is_none() && binding.is_none() {
            return Ok(json!({
                "state": "not_applicable",
                "reason": "本次任务没有资源绑定或待验证模型",
            }));
        }

        let pool_id = run_opt
            .as_ref()
            .and_then(|r| non_empty_str(r, "poolId").map(String::from))
            .or_else(|| {
                binding
                    .as_ref()
                    .and_then(|b| non_empty_str(b, "poolId").map(String::from))
            });
        let pool = match &pool_id {
            Some(pid) => Some(store.require("channelPool", pid)?),
            None => None,
        };
        let mut selection: Option<Value> = None;
        if let Some(ref pl) = pool {
            if run_opt.is_none() {
                let candidates = pool_candidates(
                    &store,
                    pl,
                    &task,
                    &excluded_offerings,
                    Utc::now().timestamp_millis(),
                );
                selection = candidates.into_iter().next();
                if selection.is_none() {
                    return Ok(json!({
                        "state": "skip",
                        "poolId": pl.get("id"),
                        "reason": "渠道池暂无符合要求且有可用额度的模型",
                    }));
                }
                pending = None;
            }
        }

        let channel_id = run_opt
            .as_ref()
            .and_then(|r| non_empty_str(r, "channelId"))
            .or_else(|| selection.as_ref().and_then(|s| non_empty_str(s, "channelId")))
            .or_else(|| {
                pending
                    .as_ref()
                    .and_then(|p| p.get("input"))
                    .and_then(|i| non_empty_str(i, "channelId"))
            })
            .or_else(|| binding.as_ref().and_then(|b| non_empty_str(b, "channelId")))
            .unwrap_or("")
            .to_string();

        let model_id = run_opt
            .as_ref()
            .and_then(|r| non_empty_str(r, "modelId"))
            .or_else(|| selection.as_ref().and_then(|s| non_empty_str(s, "modelId")))
            .or_else(|| {
                pending
                    .as_ref()
                    .and_then(|p| p.get("input"))
                    .and_then(|i| non_empty_str(i, "modelId"))
            })
            .or_else(|| binding.as_ref().and_then(|b| non_empty_str(b, "modelId")))
            .unwrap_or("")
            .to_string();

        let o = eval_offering(&mut store, &channel_id, &model_id)?;
        let c = store.require("channel", &channel_id)?;
        if let Some(blk) = task_block(&c, &task) {
            return Ok(json!({ "state": "not_applicable", "reason": blk }));
        }
        let acct = non_empty_str(&c, "accountId").and_then(|aid| store.get("account", aid));
        let rights = entitlement(acct.as_ref(), Utc::now());
        if rights.get("available").and_then(Value::as_bool) != Some(true) {
            let st = if binding.as_ref().and_then(|b| str_field(b, "unavailable")) == Some("skip") {
                "skip"
            } else {
                "not_applicable"
            };
            return Ok(json!({
                "state": st,
                "reason": string_vec(rights.get("reasons")).join("、"),
            }));
        }

        let now_ms = Utc::now().timestamp_millis();
        let maint_ms = (policies(&store)
            .get("maintenanceHours")
            .and_then(Value::as_f64)
            .unwrap_or(6.0)
            * 3_600_000.0) as i64;
        if execution_mode == "preview" && run_opt.is_none() {
            let cat_ok = c
                .get("catalogObservation")
                .and_then(|co| str_field(co, "status"))
                == Some("ok");
            let o_cat_ok = o
                .get("catalog")
                .and_then(|co| co.get("present"))
                .and_then(Value::as_bool)
                == Some(true);
            let scan_ms = non_empty_str(&c, "lastScanAt")
                .and_then(parse_iso_ms)
                .unwrap_or(0);
            let bal_cur = rights
                .get("balanceCurrent")
                .and_then(Value::as_bool)
                == Some(true);
            if !cat_ok || !o_cat_ok || now_ms - scan_ms > maint_ms || !bal_cur {
                return Ok(json!({
                    "state": "not_applicable",
                    "reason": "等待新目录及权益观察后再验证预览",
                }));
            }
        }

        if run_opt.is_none() {
            let budget = maint_budget(&store);
            let rem = budget.get("remaining").and_then(Value::as_i64).unwrap_or(0);
            let today = day_key(Utc::now(), "Asia/Shanghai");
            let pend_today = pending.as_ref().is_some_and(|p| {
                let ts = non_empty_str(p, "executionStartedAt")
                    .or_else(|| non_empty_str(p, "startedAt"))
                    .or_else(|| non_empty_str(p, "createdAt"))
                    .unwrap_or("");
                day_key_iso(ts, "Asia/Shanghai") == today
            });
            if rem <= 0 && !pend_today {
                return Ok(json!({
                    "state": "not_applicable",
                    "reason": "今日验证预算已用完，等待次日",
                }));
            }
        }

        let c_conn = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
        let run = match run_opt {
            Some(existing_r) => existing_r,
            None => {
                let created_at = now_iso();
                let mut rm = Map::new();
                rm.insert("id".to_string(), json!(run_full_id));
                rm.insert("source".to_string(), json!(source));
                rm.insert("externalId".to_string(), json!(in_run_id));
                rm.insert("taskId".to_string(), json!(in_task_id));
                rm.insert("channelId".to_string(), json!(channel_id));
                rm.insert("modelId".to_string(), json!(model_id));
                rm.insert("connectionVersion".to_string(), json!(c_conn));
                if let Some(ref pend) = pending {
                    if let Some(pid) = pend.get("id") {
                        rm.insert("operationId".to_string(), pid.clone());
                    }
                }
                if let Some(ref b) = binding {
                    if let Some(bid) = b.get("id") {
                        rm.insert("bindingId".to_string(), bid.clone());
                    }
                }
                rm.insert("executionMode".to_string(), json!(execution_mode));
                rm.insert(
                    "requiredCapabilities".to_string(),
                    task.get("requiredCapabilities")
                        .filter(|v| v.is_array())
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                );
                if let Some(ref pl) = pool {
                    rm.insert(
                        "poolId".to_string(),
                        pl.get("id").cloned().unwrap_or(Value::Null),
                    );
                    rm.insert(
                        "poolVersion".to_string(),
                        pl.get("version").cloned().unwrap_or(json!(1)),
                    );
                    let pr_id = non_empty_str(input, "poolRunId").unwrap_or(in_run_id);
                    rm.insert("poolRunId".to_string(), json!(pr_id));
                    if let Some(ref sel) = selection {
                        rm.insert("selection".to_string(), sel.clone());
                    }
                }
                rm.insert("createdAt".to_string(), json!(created_at));
                let saved_r = store.put("run", Value::Object(rm))?;
                if pool.is_some() && selection.is_some() {
                    let mut om = o.as_object().cloned().unwrap_or_default();
                    om.insert(
                        "lastPoolSelectionAt".to_string(),
                        saved_r.get("createdAt").cloned().unwrap_or(Value::Null),
                    );
                    store.put("offering", Value::Object(om))?;
                }
                saved_r
            }
        };

        if let Some(op_id) = non_empty_str(&run, "operationId") {
            let cur_op = store.require("operation", op_id)?;
            if non_empty_str(&cur_op, "claimedRunId").is_none() {
                let mut ch = Map::new();
                ch.insert("state".to_string(), json!("running"));
                ch.insert("stage".to_string(), json!("cron 正在验证指定渠道"));
                ch.insert(
                    "claimedRunId".to_string(),
                    run.get("id").cloned().unwrap_or(Value::Null),
                );
                ch.insert(
                    "executionStartedAt".to_string(),
                    run.get("createdAt").cloned().unwrap_or(Value::Null),
                );
                op_update(&mut store, op_id, &ch)?;
            }
        }

        let r_conn = run
            .get("connectionVersion")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        if c_conn != r_conn {
            return Err(Problem::new(
                409,
                "本次验证期间连接配置已改变，不重复使用旧配置",
            ));
        }

        let oid = str_field(&o, "id").unwrap_or("").to_string();
        let fresh_o = store.require("offering", &oid)?;
        let hdrs = channel_headers(&store, &c);
        (run, fresh_o, c, pool, channel_id, model_id, hdrs)
    };

    let (run, fresh_o, c, pool, channel_id, model_id, ch_hdrs) = prep_info;
    let run_id_full = str_field(&run, "id").unwrap_or("").to_string();
    let oid = str_field(&fresh_o, "id").unwrap_or("").to_string();
    let origin = if execution_mode == "preview" {
        "evaluation"
    } else {
        "live"
    };

    let config = match gw_inference(
        store_mutex,
        fetcher,
        allow_writes,
        &fresh_o,
        &run_id_full,
        origin,
    )
    .await
    {
        Ok(cfg) => cfg,
        Err(err) => {
            let Some(pl) = pool else {
                return Err(err);
            };
            let at = now_iso();
            let reason = err.formatted_message();
            let c_conn = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
            {
                let mut store = store_mutex.lock().unwrap();
                let mut rm = run.as_object().cloned().unwrap_or_default();
                rm.insert("completedAt".to_string(), json!(at));
                rm.insert("preparationFailed".to_string(), json!(true));
                rm.insert(
                    "verification".to_string(),
                    json!({
                        "result": "unconfirmed",
                        "quality": "unknown",
                        "reason": reason,
                        "at": at,
                        "method": "preparation",
                    }),
                );
                store.put("run", Value::Object(rm))?;

                let cur_o = store.require("offering", &oid)?;
                let mut om = cur_o.as_object().cloned().unwrap_or_default();
                om.insert(
                    "poolFailure".to_string(),
                    json!({
                        "at": at,
                        "connectionVersion": c_conn,
                        "reason": reason,
                        "errorType": "upstream",
                    }),
                );
                store.put("offering", Value::Object(om))?;
            }
            let cleanup_ok = gw_revoke(store_mutex, fetcher, &run_id_full).await.is_ok()
                && gw_pause_evaluation(store_mutex, fetcher, &oid)
                    .await
                    .is_ok();
            if !cleanup_ok {
                let mut store = store_mutex.lock().unwrap();
                if let Ok(cur_r) = store.require("run", &run_id_full) {
                    let mut rm = cur_r.as_object().cloned().unwrap_or_default();
                    rm.insert("credentialCleanupPending".to_string(), json!(true));
                    let _ = store.put("run", Value::Object(rm));
                }
            }
            return Ok(json!({
                "state": "unavailable",
                "runId": in_run_id,
                "channelId": channel_id,
                "modelId": model_id,
                "poolId": pl.get("id"),
                "maxAttempts": pl.get("maxAttempts"),
                "reason": "候选渠道准备失败，按池优先级尝试下一项",
            }));
        }
    };

    let mut hdr_map = Map::new();
    for h in ch_hdrs {
        if let (Some(n), Some(v)) = (str_field(&h, "name"), h.get("value")) {
            hdr_map.insert(n.to_string(), v.clone());
        }
    }
    let mut cfg_out = config.as_object().cloned().unwrap_or_default();
    cfg_out.insert(
        "protocol".to_string(),
        c.get("protocol").cloned().unwrap_or_else(|| json!("OpenAI")),
    );
    cfg_out.insert("headers".to_string(), Value::Object(hdr_map));
    cfg_out.insert("allowFallback".to_string(), json!(false));

    let expires_at = ms_to_iso(Utc::now().timestamp_millis() + 3_600_000);
    let mut resp = Map::new();
    resp.insert("state".to_string(), json!("prepared"));
    resp.insert("runId".to_string(), json!(in_run_id));
    resp.insert("channelId".to_string(), json!(channel_id));
    resp.insert("modelId".to_string(), json!(model_id));
    if let Some(pl) = pool {
        resp.insert(
            "poolId".to_string(),
            pl.get("id").cloned().unwrap_or(Value::Null),
        );
        resp.insert(
            "poolRunId".to_string(),
            run.get("poolRunId").cloned().unwrap_or(Value::Null),
        );
        resp.insert(
            "maxAttempts".to_string(),
            pl.get("maxAttempts").cloned().unwrap_or(Value::Null),
        );
        resp.insert(
            "selection".to_string(),
            run.get("selection").cloned().unwrap_or(Value::Null),
        );
    }
    resp.insert(
        "operationId".to_string(),
        run.get("operationId")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(Value::Null),
    );
    resp.insert("configuration".to_string(), Value::Object(cfg_out));
    resp.insert("expiresAt".to_string(), json!(expires_at));
    Ok(Value::Object(resp))
}

pub async fn eval_result(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    input: &Value,
    source: &str,
) -> Result<Value, Problem> {
    let in_run_id = str_field(input, "runId").unwrap_or("");
    let run_full_id = format!("{source}:{in_run_id}");

    let (run, already_completed, offering_for_ev) = {
        let mut store = store_mutex.lock().unwrap();
        let run = store.require("run", &run_full_id)?;
        let r_cid = str_field(&run, "channelId").unwrap_or("");
        let r_mid = str_field(&run, "modelId").unwrap_or("");
        let oid = format!("{r_cid}:{r_mid}");
        if non_empty_str(&run, "completedAt").is_some() {
            let o = store.require("offering", &oid)?;
            let ver = run.get("verification").cloned().unwrap_or(Value::Null);
            eval_complete(&mut store, &o, ver)?;
            (run, true, o)
        } else {
            if non_empty_str(input, "actualChannelId").is_none()
                || non_empty_str(input, "actualModelId").is_none()
            {
                return Err(Problem::new(400, "任务结果必须说明实际使用的渠道与模型"));
            }
            let _ = store.require("channel", r_cid)?;
            let o = store.require("offering", &oid)?;
            (run, false, o)
        }
    };

    if already_completed {
        let _ = gw_revoke(store_mutex, fetcher, &run_full_id).await;
        return Ok(json!({
            "acknowledged": true,
            "runId": in_run_id,
        }));
    }

    let evidence = gw_evidence(store_mutex, fetcher, &run_full_id, &offering_for_ev).await?;

    let r_cid = str_field(&run, "channelId").unwrap_or("").to_string();
    let r_mid = str_field(&run, "modelId").unwrap_or("").to_string();
    let oid = format!("{r_cid}:{r_mid}");
    let r_conn = run
        .get("connectionVersion")
        .and_then(Value::as_i64)
        .unwrap_or(1);

    let in_res = str_field(input, "result").unwrap_or("unknown");
    let act_cid = str_field(input, "actualChannelId").unwrap_or("");
    let act_mid = str_field(input, "actualModelId").unwrap_or("");
    let used_fallback = input.get("usedFallback").and_then(Value::as_bool) == Some(true);
    let ev_observed = evidence.get("observed").and_then(Value::as_bool) == Some(true);

    if in_res == "success"
        && !ev_observed
        && act_cid == r_cid
        && act_mid == r_mid
        && !used_fallback
    {
        return Err(Problem::new(
            409,
            "等待 New API 请求记录，保留回执补交，不重复执行任务",
        ));
    }

    let result_val = {
        let mut store = store_mutex.lock().unwrap();
        let current = store.require("channel", &r_cid)?;
        let cur_conn = current
            .get("connectionVersion")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        let o = store.require("offering", &oid)?;

        let ev_matched = evidence.get("matched").and_then(Value::as_bool) == Some(true);
        let ev_succ = evidence.get("successful").and_then(Value::as_bool) == Some(true);
        let matched = ev_matched
            && act_cid == r_cid
            && act_mid == r_mid
            && !used_fallback
            && cur_conn == r_conn;

        let req_caps = string_vec(run.get("requiredCapabilities"));
        let acc_checks = input.get("acceptanceChecks").and_then(Value::as_object);
        let caps_ok = req_caps.iter().all(|cap| {
            acc_checks
                .and_then(|m| m.get(cap))
                .and_then(Value::as_bool)
                == Some(true)
        });
        let in_acc = non_empty_str(input, "acceptance");
        let passed = matched && ev_succ && in_res == "success" && in_acc == Some("passed") && caps_ok;

        let final_res_str = if passed {
            "success"
        } else if matched && (in_res == "failure" || in_acc == Some("failed")) {
            "failure"
        } else {
            "unconfirmed"
        };

        let err_sum = non_empty_str(input, "errorSummary");
        let reason = if !matched {
            err_sum
                .unwrap_or("实际渠道模型不匹配或发生备用切换")
                .to_string()
        } else if passed {
            "实际渠道与模型一致，任务验收通过".to_string()
        } else {
            err_sum
                .unwrap_or("任务未通过日期、结构或来源验收")
                .to_string()
        };

        let ev_req_ids = evidence.get("requestIds").cloned().unwrap_or(Value::Null);
        let first_ev_req = ev_req_ids
            .as_array()
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or(Value::Null);
        let req_id = input
            .get("requestId")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(first_ev_req);

        let prev_ver = o.get("verification").filter(|v| v.is_object());
        let prev_conn = prev_ver
            .and_then(|pv| pv.get("connectionVersion"))
            .and_then(Value::as_i64)
            .unwrap_or(1);
        let prev_samples = if prev_conn == r_conn {
            prev_ver
                .and_then(|pv| pv.get("stableSamples"))
                .and_then(Value::as_i64)
                .unwrap_or(0)
        } else {
            0
        };
        let stable_samples = if passed { prev_samples + 1 } else { 0 };
        let req_stable = policies(&store)
            .get("unstableSuccesses")
            .and_then(Value::as_i64)
            .filter(|&n| n > 0)
            .unwrap_or(3);

        let mut res_map = Map::new();
        res_map.insert("result".to_string(), json!(final_res_str));
        res_map.insert("connectionVersion".to_string(), json!(r_conn));
        res_map.insert(
            "at".to_string(),
            input.get("occurredAt").cloned().unwrap_or_else(|| json!(now_iso())),
        );
        res_map.insert("method".to_string(), json!("cron"));
        res_map.insert("runId".to_string(), json!(run_full_id));
        if let Some(op_id) = run.get("operationId").filter(|v| !v.is_null()) {
            res_map.insert("operationId".to_string(), op_id.clone());
        }
        if !req_id.is_null() {
            res_map.insert("requestId".to_string(), req_id);
        }
        if !ev_req_ids.is_null() {
            res_map.insert("requestIds".to_string(), ev_req_ids);
        }
        for opt_k in [
            "errorType",
            "latencyMs",
            "artifactRef",
            "materialDate",
            "acceptanceChecks",
        ] {
            if let Some(v) = input.get(opt_k).filter(|v| !v.is_null()) {
                res_map.insert(opt_k.to_string(), v.clone());
            }
        }
        res_map.insert(
            "verifiedCapabilities".to_string(),
            json!(if passed { req_caps } else { Vec::new() }),
        );
        res_map.insert(
            "executionMode".to_string(),
            json!(non_empty_str(&run, "executionMode").unwrap_or("scheduled")),
        );
        res_map.insert(
            "quality".to_string(),
            json!(in_acc.unwrap_or("unknown")),
        );
        res_map.insert(
            "capabilityClass".to_string(),
            json!(non_empty_str(input, "capabilityClass").unwrap_or("unclassified")),
        );
        res_map.insert("reason".to_string(), json!(reason));
        res_map.insert("stableSamples".to_string(), json!(stable_samples));
        res_map.insert("requiredStableSamples".to_string(), json!(req_stable));
        let result_obj = Value::Object(res_map);

        let occ_at = str_field(input, "occurredAt").unwrap_or("");
        store.transaction(|store| {
            let mut rm = run.as_object().cloned().unwrap_or_default();
            rm.insert("completedAt".to_string(), json!(now_iso()));
            rm.insert("verification".to_string(), result_obj.clone());
            store.put("run", Value::Object(rm))?;

            let mut caps = Map::new();
            for name in ["vision", "tool_calling"] {
                if acc_checks
                    .and_then(|m| m.get(name))
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    caps.insert(name.to_string(), json!(true));
                }
            }
            if err_sum == Some("ai_vision_check_failed") {
                caps.insert("vision".to_string(), json!(false));
            }
            if matches!(
                err_sum,
                Some("ai_single_tool_call_required" | "ai_invalid_tool_call")
            ) {
                caps.insert("tool_calling".to_string(), json!(false));
            }

            let mut om = o.as_object().cloned().unwrap_or_default();
            om.insert("verification".to_string(), result_obj.clone());
            if matched && ev_succ && !caps.is_empty() {
                let mut merged_caps = o
                    .get("capabilityEvidence")
                    .filter(|ce| ce.get("connectionVersion").and_then(Value::as_i64) == Some(r_conn))
                    .and_then(|ce| ce.get("capabilities"))
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let has_false = caps.values().any(|v| v.as_bool() == Some(false));
                for (k, v) in caps {
                    merged_caps.insert(k, v);
                }
                let mut ce = Map::new();
                ce.insert("at".to_string(), json!(occ_at));
                ce.insert("connectionVersion".to_string(), json!(r_conn));
                ce.insert("capabilities".to_string(), Value::Object(merged_caps));
                if has_false {
                    if let Some(occ_ms) = parse_iso_ms(occ_at) {
                        ce.insert(
                            "recheckAfter".to_string(),
                            json!(ms_to_iso(occ_ms + 7 * 86_400_000)),
                        );
                    }
                } else if let Some(prev_ra) = o
                    .get("capabilityEvidence")
                    .and_then(|p| p.get("recheckAfter"))
                    .filter(|v| !v.is_null())
                {
                    ce.insert("recheckAfter".to_string(), prev_ra.clone());
                }
                om.insert("capabilityEvidence".to_string(), Value::Object(ce));
            }
            if is_truthy(run.get("poolId")) {
                let pf = if in_res == "failure" || in_acc == Some("failed") {
                    let rsn_str = err_sum
                        .or_else(|| str_field(&result_obj, "reason"))
                        .unwrap_or("");
                    json!({
                        "at": occ_at,
                        "connectionVersion": r_conn,
                        "reason": rsn_str,
                        "errorType": non_empty_str(input, "errorType").unwrap_or("upstream"),
                    })
                } else {
                    Value::Null
                };
                om.insert("poolFailure".to_string(), pf);
            }
            store.put("offering", Value::Object(om))?;

            if let Some(op_id) = non_empty_str(&run, "operationId") {
                let mut ch = Map::new();
                ch.insert("state".to_string(), json!("succeeded"));
                ch.insert("stage".to_string(), json!("任务结果已回收"));
                ch.insert("result".to_string(), result_obj.clone());
                ch.insert("finishedAt".to_string(), json!(now_iso()));
                op_update(store, op_id, &ch)?;
            }
            Ok(())
        })?;

        let fresh_o = store.require("offering", &oid)?;
        eval_complete(&mut store, &fresh_o, result_obj.clone())?;
        result_obj
    };

    let _ = gw_pause_evaluation(store_mutex, fetcher, &oid).await;
    if gw_revoke(store_mutex, fetcher, &run_full_id).await.is_err() {
        let mut store = store_mutex.lock().unwrap();
        if let Ok(cur_r) = store.require("run", &run_full_id) {
            let mut rm = cur_r.as_object().cloned().unwrap_or_default();
            rm.insert("credentialCleanupPending".to_string(), json!(true));
            let _ = store.put("run", Value::Object(rm));
        }
    }

    Ok(json!({
        "acknowledged": true,
        "runId": in_run_id,
        "verification": result_val,
    }))
}

// --- Maintenance (maintenance.mjs) ---

pub fn maint_pilot_verified(
    store: &mut Store,
    offering: &Value,
    verification: &Value,
) -> Result<(), Problem> {
    let Some(pilot) = store.setting("automationPilot").filter(|v| v.is_object()) else {
        return Ok(());
    };
    let p = policies(store);
    if str_field(&pilot, "state") != Some("waiting")
        || p.get("enabled").and_then(Value::as_bool) != Some(true)
        || offering.get("channelId") != pilot.get("channelId")
        || offering.get("modelId") != pilot.get("modelId")
        || str_field(verification, "method") != Some("cron")
        || str_field(verification, "executionMode") != Some("preview")
        || str_field(verification, "result") != Some("success")
        || str_field(verification, "quality") != Some("passed")
    {
        return Ok(());
    }
    let Some(run) = non_empty_str(verification, "runId").and_then(|rid| store.get("run", rid)) else {
        return Ok(());
    };
    let p_ref = pilot.get("taskRef");
    if run.get("taskId") != p_ref.and_then(|r| r.get("id"))
        || run.get("source") != p_ref.and_then(|r| r.get("source"))
    {
        return Ok(());
    }
    let mut next_p = p.as_object().cloned().unwrap_or_default();
    next_p.insert("autoApply".to_string(), json!(true));
    store.set_setting("maintenancePolicy", &Value::Object(next_p))?;

    let mut next_pilot = pilot.as_object().cloned().unwrap_or_default();
    next_pilot.insert("state".to_string(), json!("applying"));
    next_pilot.insert(
        "runId".to_string(),
        run.get("id").cloned().unwrap_or(Value::Null),
    );
    store.set_setting("automationPilot", &Value::Object(next_pilot))?;
    Ok(())
}

pub fn maint_pilot_applied(store: &mut Store, job: &Value) -> Result<(), Problem> {
    let Some(pilot) = store.setting("automationPilot").filter(|v| v.is_object()) else {
        return Ok(());
    };
    let p = policies(store);
    let p_mid = str_field(&pilot, "modelId").unwrap_or("");
    let job_models = job
        .get("payload")
        .map(|pl| string_vec(pl.get("models")))
        .unwrap_or_default();
    if str_field(&pilot, "state") != Some("applying")
        || p.get("enabled").and_then(Value::as_bool) != Some(true)
        || p.get("autoApply").and_then(Value::as_bool) != Some(true)
        || str_field(job, "target") != Some("newapi")
        || job.get("subject") != pilot.get("channelId")
        || !job_models.iter().any(|m| m == p_mid)
    {
        return Ok(());
    }

    store.transaction(|store| {
        for c in store.list("channel") {
            if auto_scope(store, &c) {
                let ver = c.get("version").and_then(Value::as_i64).unwrap_or(1);
                let mut cm = c.as_object().cloned().unwrap_or_default();
                cm.insert("mode".to_string(), json!("auto"));
                cm.insert("version".to_string(), json!(ver + 1));
                store.put("channel", Value::Object(cm))?;
            }
        }
        let mut next_p = p.as_object().cloned().unwrap_or_default();
        next_p.insert("smokeEnabled".to_string(), json!(true));
        store.set_setting("maintenancePolicy", &Value::Object(next_p))?;

        let mut next_pilot = pilot.as_object().cloned().unwrap_or_default();
        next_pilot.insert("state".to_string(), json!("completed"));
        next_pilot.insert("appliedAt".to_string(), json!(now_iso()));
        store.set_setting("automationPilot", &Value::Object(next_pilot))?;
        Ok(())
    })
}

pub fn maint_budget(store: &Store) -> Value {
    let today = day_key(Utc::now(), "Asia/Shanghai");
    let limit = policies(store)
        .get("maxEvaluationsPerDay")
        .and_then(Value::as_i64)
        .unwrap_or(20);
    let mut reservations: HashSet<String> = HashSet::new();

    let eval_ops = store.list_operations_where(
        "AND json_extract(data,'$.kind')='evaluate' AND json_extract(data,'$.state')!='cancelled'",
        &[],
    );
    for o in eval_ops {
        let ts = non_empty_str(&o, "executionStartedAt")
            .or_else(|| non_empty_str(&o, "startedAt"))
            .or_else(|| non_empty_str(&o, "createdAt"))
            .unwrap_or("");
        if day_key_iso(ts, "Asia/Shanghai") == today {
            if let Some(oid) = non_empty_str(&o, "id") {
                reservations.insert(format!("operation:{oid}"));
            }
        }
    }
    for run in store.list("run") {
        let ts = non_empty_str(&run, "createdAt").unwrap_or("");
        if day_key_iso(ts, "Asia/Shanghai") == today {
            if let Some(op_id) = non_empty_str(&run, "operationId") {
                reservations.insert(format!("operation:{op_id}"));
            } else if let Some(rid) = non_empty_str(&run, "id") {
                reservations.insert(format!("run:{rid}"));
            }
        }
    }

    let used = reservations.len() as i64;
    json!({
        "date": today,
        "used": used,
        "limit": limit,
        "remaining": (limit - used).max(0),
    })
}

fn maint_task_for_cached(
    c: &Value,
    model_id: Option<&str>,
    tasks: &[Value],
    bindings: &[Value],
    bm_work: bool,
) -> Option<Value> {
    let cid = str_field(c, "id").unwrap_or("");
    for b in bindings {
        let b_en = b.get("enabled").and_then(Value::as_bool) == Some(true);
        let b_cid_ok = str_field(b, "channelId") == Some(cid);
        let b_disc = b
            .get("discoverNewModels")
            .and_then(Value::as_bool)
            == Some(true);
        let mid_ok = model_id.is_none_or(|m| str_field(b, "modelId") == Some(m) || b_disc);
        if !b_en || !b_cid_ok || !mid_ok {
            continue;
        }
        let b_src = b.get("taskRef").and_then(|tr| str_field(tr, "source"));
        let b_tid = b.get("taskRef").and_then(|tr| str_field(tr, "id"));
        if let Some(task) = tasks.iter().find(|t| {
            str_field(t, "source") == b_src && str_field(t, "externalId") == b_tid
        }) {
            if task.get("enabled").and_then(Value::as_bool) == Some(true)
                && task.get("supportsRunConfig").and_then(Value::as_bool) == Some(true)
                && task.get("supportsResult").and_then(Value::as_bool) == Some(true)
                && task_block(c, task).is_none()
            {
                return Some(b.clone());
            }
        }
    }

    let fallback = tasks.iter().find(|t| {
        t.get("enabled").and_then(Value::as_bool) == Some(true)
            && string_vec(t.get("tags")).iter().any(|tg| tg == "channel_test")
            && t.get("supportsRunConfig").and_then(Value::as_bool) == Some(true)
            && t.get("supportsResult").and_then(Value::as_bool) == Some(true)
            && t.get("supportsPreview").and_then(Value::as_bool) == Some(true)
            && (t.get("requiresBookmarkWork").and_then(Value::as_bool) != Some(true) || bm_work)
            && task_block(c, t).is_none()
    });
    fallback.map(|t| {
        json!({
            "taskRef": {
                "source": t.get("source"),
                "id": t.get("externalId"),
            },
            "validationOnly": true,
            "discoverNewModels": true,
        })
    })
}

pub fn maint_task_for(store: &Store, c: &Value, model_id: Option<&str>) -> Option<Value> {
    let tasks = store.list("task");
    let bindings = store.list("binding");
    let bm_work = has_bookmark_work(store, Utc::now().timestamp_millis());
    maint_task_for_cached(c, model_id, &tasks, &bindings, bm_work)
}

pub fn maint_status(
    store: &Store,
    c: &Value,
    allow_gateway_writes: bool,
    now_ms: i64,
) -> Value {
    let tasks = store.list("task");
    let bindings = store.list("binding");
    let bm_work = has_bookmark_work(store, now_ms);
    let p = policies(store);
    maint_status_cached(store, c, allow_gateway_writes, now_ms, &p, &tasks, &bindings, bm_work)
}

#[allow(clippy::too_many_arguments)]
fn maint_status_cached(
    store: &Store,
    c: &Value,
    allow_gateway_writes: bool,
    now_ms: i64,
    p: &Value,
    tasks: &[Value],
    bindings: &[Value],
    bm_work: bool,
) -> Value {
    let status = maintenance_status(store, c, None, now_ms);
    let p_en = p.get("enabled").and_then(Value::as_bool) == Some(true);

    let mut val_blocked: Option<String> = non_empty_str(&status, "waitingFor")
        .or_else(|| non_empty_str(&status, "validationWaitingFor"))
        .map(String::from)
        .or_else(|| gateway_block(c).map(String::from));

    if val_blocked.is_none() {
        if let Some(cat_obs) = c.get("catalogObservation").filter(|v| v.is_object()) {
            if str_field(cat_obs, "status") != Some("ok") {
                val_blocked = Some("模型目录检查未通过，等待下次扫描".to_string());
            }
        }
    }
    if val_blocked.is_none()
        && maint_task_for_cached(c, None, tasks, bindings, bm_work).is_none()
    {
        if !smoke_supported(c) {
            val_blocked = Some("等待对应客户端任务适配".to_string());
        } else if p.get("smokeEnabled").and_then(Value::as_bool) != Some(true) {
            val_blocked = Some("请绑定已适配 cron 或启用小任务".to_string());
        }
    }
    if val_blocked.is_none() && !allow_gateway_writes {
        val_blocked = Some("网关写入未开启，暂不准备验证连接".to_string());
    }

    let automatic = p_en && review_managed(store, c);
    let auto_reason = if automatic {
        Value::Null
    } else if !p_en {
        json!("自动维护已关闭")
    } else if c
        .get("management")
        .and_then(|m| m.get("fixed"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        json!("人工固定，不自动调整")
    } else if c
        .get("management")
        .and_then(|m| m.get("manualOnly"))
        .and_then(Value::as_bool)
        == Some(true)
        || str_field(c, "mode") != Some("auto")
    {
        json!("人工管理，未安排自动检查")
    } else {
        json!("本批仅自动维护允许测活的通用文字渠道")
    };

    let mut sm = status.as_object().cloned().unwrap_or_default();
    sm.insert(
        "validationBlocked".to_string(),
        val_blocked.map(Value::String).unwrap_or(Value::Null),
    );
    sm.insert("automatic".to_string(), json!(automatic));
    if !automatic {
        sm.insert("nextCheckAt".to_string(), Value::Null);
    }
    sm.insert("automaticReason".to_string(), auto_reason);
    Value::Object(sm)
}

pub fn maint_summary(store: &Store, allow_gateway_writes: bool) -> Value {
    let now_ms = Utc::now().timestamp_millis();
    let p = policies(store);
    let tasks = store.list("task");
    let raw_bindings = store.list("binding");
    let bm_work = has_bookmark_work(store, now_ms);
    let channels: Vec<Value> = store
        .list("channel")
        .into_iter()
        .filter(|c| {
            !is_truthy(c.get("mergedInto"))
                && c.get("sourceOnly").and_then(Value::as_bool) != Some(true)
                && c.get("management").and_then(|m| str_field(m, "state")) != Some("removed")
        })
        .collect();

    let rows: Vec<Value> = channels
        .iter()
        .map(|c| {
            let mut m = maint_status_cached(
                store,
                c,
                allow_gateway_writes,
                now_ms,
                &p,
                &tasks,
                &raw_bindings,
                bm_work,
            )
            .as_object()
            .cloned()
            .unwrap_or_default();
            m.insert(
                "channelId".to_string(),
                c.get("id").cloned().unwrap_or(Value::Null),
            );
            Value::Object(m)
        })
        .collect();

    let archived_checkins: Vec<Value> = store
        .list("account")
        .into_iter()
        .filter(|a| {
            !is_truthy(a.get("mergedInto"))
                && a.get("checkinArchive")
                    .and_then(|ca| ca.get("active"))
                    .and_then(Value::as_bool)
                    == Some(true)
        })
        .map(|a| {
            let mut m = a
                .get("checkinArchive")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            m.insert(
                "accountId".to_string(),
                a.get("id").cloned().unwrap_or(Value::Null),
            );
            m.insert(
                "siteId".to_string(),
                a.get("siteId").cloned().unwrap_or(Value::Null),
            );
            m.insert(
                "name".to_string(),
                a.get("name").cloned().unwrap_or(Value::Null),
            );
            Value::Object(m)
        })
        .collect();

    let tasks_ready = tasks
        .iter()
        .filter(|t| {
            t.get("enabled").and_then(Value::as_bool) == Some(true)
                && t.get("supportsRunConfig").and_then(Value::as_bool) == Some(true)
                && t.get("supportsResult").and_then(Value::as_bool) == Some(true)
        })
        .count();

    let mut coverage = Map::new();
    for reason in [
        "website",
        "balance",
        "invalid",
        "unstable",
        "call",
        "maintenance",
    ] {
        let items: Vec<Value> = rows
            .iter()
            .filter(|r| string_vec(r.get("archiveReasons")).iter().any(|x| x == reason))
            .map(|r| {
                let wf = non_empty_str(r, "waitingFor")
                    .or_else(|| non_empty_str(r, "validationBlocked"))
                    .map(|s| Value::String(s.to_string()))
                    .unwrap_or(Value::Null);
                json!({
                    "channelId": r.get("channelId"),
                    "state": r.get("state"),
                    "nextCheckAt": r.get("nextCheckAt"),
                    "waitingFor": wf,
                })
            })
            .collect();
        coverage.insert(reason.to_string(), Value::Array(items));
    }

    let bindings: Vec<Value> = raw_bindings
        .into_iter()
        .map(|b| {
            let pool_name = non_empty_str(&b, "poolId")
                .and_then(|pid| store.get("channelPool", pid))
                .and_then(|pl| pl.get("name").cloned())
                .unwrap_or(Value::Null);
            let b_src = b.get("taskRef").and_then(|tr| str_field(tr, "source"));
            let b_tid = b.get("taskRef").and_then(|tr| str_field(tr, "id"));
            let task_name = tasks
                .iter()
                .find(|t| str_field(t, "source") == b_src && str_field(t, "externalId") == b_tid)
                .and_then(|t| non_empty_str(t, "name"))
                .or(b_tid)
                .unwrap_or("")
                .to_string();
            let mut bm = b.as_object().cloned().unwrap_or_default();
            bm.insert("poolName".to_string(), pool_name);
            bm.insert("taskName".to_string(), json!(task_name));
            Value::Object(bm)
        })
        .collect();

    let mut runs = store.list("run");
    if runs.len() > 20 {
        runs.drain(0..runs.len() - 20);
    }
    runs.reverse();

    let recent_ops = store.list_operations_where(
        "AND json_extract(data,'$.kind') IN ('maintain','scan','evaluate','apply') ORDER BY rowid DESC LIMIT 30",
        &[],
    );
    let operations: Vec<Value> = recent_ops
        .into_iter()
        .map(|o| {
            let mut m = Map::new();
            for k in ["id", "kind", "state", "stage", "reason", "input", "createdAt"] {
                if let Some(v) = o.get(k) {
                    m.insert(k.to_string(), v.clone());
                }
            }
            if str_field(&o, "kind") == Some("evaluate") {
                if let Some(res) = o.get("result") {
                    m.insert("result".to_string(), res.clone());
                }
            }
            Value::Object(m)
        })
        .collect();

    json!({
        "policy": policies(store),
        "pilot": store.setting("automationPilot").unwrap_or(Value::Null),
        "budget": maint_budget(store),
        "archivedCheckins": archived_checkins,
        "gatewayWrites": allow_gateway_writes,
        "tasks": {
            "total": tasks.len(),
            "ready": tasks_ready,
        },
        "coverage": Value::Object(coverage),
        "channels": rows,
        "bindings": bindings,
        "runs": runs,
        "operations": operations,
    })
}

pub fn maint_queue(
    store: &mut Store,
    allow_gateway_writes: bool,
    channel_ids: &[String],
    cycle_id: &str,
) -> Result<Value, Problem> {
    let cid_set: HashSet<&str> = channel_ids.iter().map(String::as_str).collect();
    let mut queued: Vec<Value> = Vec::new();
    let mut waiting: Vec<Value> = Vec::new();
    let mut remaining = maint_budget(store)
        .get("remaining")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let now_ms = Utc::now().timestamp_millis();

    let channels: Vec<Value> = store
        .list("channel")
        .into_iter()
        .filter(|c| non_empty_str(c, "id").is_some_and(|id| cid_set.contains(id)))
        .collect();

    for c in channels {
        if !auto_managed(store, &c) {
            continue;
        }
        let cid = str_field(&c, "id").unwrap_or("").to_string();
        let state = maint_status(store, &c, allow_gateway_writes, now_ms);
        if let Some(blk) = non_empty_str(&state, "validationBlocked") {
            waiting.push(json!({ "channelId": cid, "reason": blk }));
            continue;
        }
        let c_conn = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
        let val_scan_at = c
            .get("maintenance")
            .and_then(|m| non_empty_str(m, "validationScanAt"));
        let val_conn = c
            .get("maintenance")
            .and_then(|m| m.get("validationConnectionVersion"))
            .and_then(Value::as_i64);
        if val_scan_at.is_some()
            && val_scan_at == non_empty_str(&c, "lastScanAt")
            && val_conn == Some(c_conn)
        {
            continue;
        }

        let before = queued.len();
        let candidates = scan_candidates(store, &cid)?;
        if candidates.is_empty() {
            waiting.push(json!({
                "channelId": cid,
                "reason": "暂无需要验证的认可模型；已通过模型不重复测试",
            }));
            continue;
        }

        let active_evals = store.list_operations_where(
            "AND json_extract(data,'$.kind')='evaluate' AND json_extract(data,'$.state') IN ('queued','running','waiting')",
            &[],
        );
        let p = policies(store);
        let smoke_en = p.get("smokeEnabled").and_then(Value::as_bool) == Some(true);

        for o in candidates {
            let mid = str_field(&o, "modelId").unwrap_or("");
            let oid = str_field(&o, "id").unwrap_or("");
            let already_active = active_evals.iter().any(|op| {
                op.get("input").is_some_and(|inp| {
                    str_field(inp, "channelId") == Some(cid.as_str())
                        && str_field(inp, "modelId") == Some(mid)
                })
            });
            if already_active {
                continue;
            }
            if remaining <= 0 {
                waiting.push(json!({ "channelId": cid, "reason": "今日验证次数已用完" }));
                break;
            }
            let binding = maint_task_for(store, &c, Some(mid));
            if binding.is_none() && (!smoke_en || !smoke_supported(&c)) {
                waiting.push(json!({
                    "channelId": cid,
                    "modelId": mid,
                    "reason": "等待该模型的兼容 cron 绑定或小任务适配",
                }));
                continue;
            }
            let mut eval_in = Map::new();
            eval_in.insert(
                "requestId".to_string(),
                json!(format!("maintenance:{cycle_id}:{oid}")),
            );
            eval_in.insert("channelId".to_string(), json!(cid));
            eval_in.insert("modelId".to_string(), json!(mid));
            if let Some(b) = binding {
                if let Some(tr) = b.get("taskRef") {
                    eval_in.insert("taskRef".to_string(), tr.clone());
                }
                if let Some(bid) = b.get("id").filter(|v| !v.is_null()) {
                    eval_in.insert("bindingId".to_string(), bid.clone());
                }
                let val_only = b.get("validationOnly").and_then(Value::as_bool) == Some(true);
                eval_in.insert(
                    "executionMode".to_string(),
                    json!(if val_only { "preview" } else { "scheduled" }),
                );
            }
            eval_in.insert("automatic".to_string(), json!(true));
            eval_in.insert("parentId".to_string(), json!(cycle_id));

            let op = op_start(store, "evaluate", &Value::Object(eval_in))?;
            if let Some(op_id) = op.get("id") {
                queued.push(op_id.clone());
            }
            remaining -= 1;
        }

        if queued.len() > before {
            let cur_c = store.require("channel", &cid)?;
            let mut maint = cur_c
                .get("maintenance")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(lsa) = cur_c.get("lastScanAt") {
                maint.insert("validationScanAt".to_string(), lsa.clone());
            }
            maint.insert("validationConnectionVersion".to_string(), json!(c_conn));
            let mut cm = cur_c.as_object().cloned().unwrap_or_default();
            cm.insert("maintenance".to_string(), Value::Object(maint));
            store.put("channel", Value::Object(cm))?;
        }
    }

    Ok(json!({
        "queued": queued,
        "waiting": waiting,
        "budget": maint_budget(store),
    }))
}

pub async fn maint_run<F>(
    store_mutex: &Arc<Mutex<Store>>,
    fetcher: &Arc<dyn Fetcher>,
    allow_gateway_writes: bool,
    input: &Value,
    progress: F,
    operation_id: &str,
) -> Result<Value, Problem>
where
    F: Fn(Map<String, Value>) + Send + Sync + 'static,
{
    let prog_arc = Arc::new(progress);
    let prog_for_scan = {
        let p = Arc::clone(&prog_arc);
        move |m: Map<String, Value>| p(m)
    };
    let scan = run_scan(store_mutex, fetcher, input, prog_for_scan).await?;
    let channel_ids: Vec<String> = scan
        .get("sites")
        .and_then(Value::as_array)
        .map(|sites| {
            sites
                .iter()
                .flat_map(|s| {
                    s.get("channelCatalogs")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                })
                .filter(|cat| str_field(cat, "status") == Some("ok"))
                .filter_map(|cat| non_empty_str(&cat, "channelId").map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let validation = {
        let mut store = store_mutex.lock().unwrap();
        maint_queue(&mut store, allow_gateway_writes, &channel_ids, operation_id)?
    };
    let has_queued = validation
        .get("queued")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());

    let mut res_map = scan.as_object().cloned().unwrap_or_default();
    res_map.insert("validation".to_string(), validation);
    let res_val = Value::Object(res_map);

    let mut fin_prog = Map::new();
    fin_prog.insert(
        "stage".to_string(),
        json!(if has_queued {
            "扫描完成，任务验证已排队"
        } else {
            "扫描完成，等待验证条件"
        }),
    );
    fin_prog.insert("result".to_string(), res_val.clone());
    prog_arc(fin_prog);

    Ok(res_val)
}

// --- Scheduler (scheduler.mjs) ---

pub fn scheduler_tick(
    store: &mut Store,
    allow_gateway_writes: bool,
    last_minute: &AtomicI64,
) -> Result<(), Problem> {
    let now_ms = Utc::now().timestamp_millis();
    let minute = now_ms / 60_000;
    if last_minute.swap(minute, AtomicOrdering::SeqCst) == minute {
        return Ok(());
    }

    let p = policies(store);
    let slot = minute;

    let is_due = |store: &mut Store, key: &str, minutes: i64| -> Result<bool, Problem> {
        let skey = format!("schedule:{key}");
        let last = store
            .setting(&skey)
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if now_ms - last < minutes * 60_000 {
            return Ok(false);
        }
        store.set_setting(&skey, &json!(now_ms))?;
        Ok(true)
    };

    let active = store.list_operations_where(
        "AND json_extract(data,'$.state') IN ('queued','running')",
        &[],
    );
    let sources = store
        .setting("sources")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    for s in sources {
        let sid = str_field(&s, "id").unwrap_or("");
        if str_field(&s, "kind") != Some("newapi")
            || s.get("enabled").and_then(Value::as_bool) == Some(false)
            || s.get("syncEnabled").and_then(Value::as_bool) != Some(true)
        {
            continue;
        }
        let busy = active.iter().any(|o| {
            matches!(str_field(o, "kind"), Some("sync" | "preview"))
                && o.get("input").and_then(|i| str_field(i, "sourceId")) == Some(sid)
        });
        if busy {
            continue;
        }
        let inv_min = s
            .get("inventoryMinutes")
            .and_then(Value::as_i64)
            .filter(|&n| n > 0)
            .unwrap_or(10);
        let calls_min = s
            .get("callsMinutes")
            .and_then(Value::as_i64)
            .filter(|&n| n > 0)
            .unwrap_or(1);
        if is_due(store, &format!("inventory:{sid}"), inv_min)? {
            let _ = is_due(store, &format!("calls:{sid}"), 0)?;
            let _ = op_start(
                store,
                "sync",
                &json!({
                    "requestId": format!("auto-sync:{sid}:{slot}"),
                    "sourceId": sid,
                    "scope": "all",
                }),
            );
        } else if is_due(store, &format!("calls:{sid}"), calls_min)? {
            let _ = op_start(
                store,
                "sync",
                &json!({
                    "requestId": format!("auto-calls:{sid}:{slot}"),
                    "sourceId": sid,
                    "scope": "calls",
                }),
            );
        }
    }

    if !has_bookmark_work(store, now_ms) {
        let waiting_evals = store.list_operations_where(
            "AND json_extract(data,'$.kind')='evaluate' AND json_extract(data,'$.state')='waiting'",
            &[],
        );
        let tasks = store.list("task");
        for op in waiting_evals {
            if non_empty_str(&op, "claimedRunId").is_some() {
                continue;
            }
            let Some(inp) = op.get("input") else {
                continue;
            };
            if inp.get("automatic").and_then(Value::as_bool) != Some(true) {
                continue;
            }
            if let Some(tref) = inp.get("taskRef") {
                let t_src = str_field(tref, "source");
                let t_id = str_field(tref, "id");
                let req_bm = tasks
                    .iter()
                    .find(|t| {
                        str_field(t, "source") == t_src && str_field(t, "externalId") == t_id
                    })
                    .and_then(|t| t.get("requiresBookmarkWork"))
                    .and_then(Value::as_bool)
                    == Some(true);
                if req_bm {
                    let oid = str_field(&op, "id").unwrap_or("");
                    let mut ch = Map::new();
                    ch.insert("state".to_string(), json!("cancelled"));
                    ch.insert(
                        "stage".to_string(),
                        json!("当前没有待处理书签，等待下一次真实任务"),
                    );
                    let _ = op_update(store, oid, &ch);
                }
            }
        }
    }

    if p.get("enabled").and_then(Value::as_bool) != Some(true) {
        return Ok(());
    }
    reconcile_checkin_archives(store)?;

    let mut due_ids: Vec<String> = Vec::new();
    for c in store.list("channel") {
        if !review_managed(store, &c) {
            continue;
        }
        let cid = str_field(&c, "id").unwrap_or("");
        let status = maint_status(store, &c, allow_gateway_writes, now_ms);
        let next_due = non_empty_str(&status, "nextCheckAt")
            .and_then(parse_iso_ms)
            .is_some_and(|ms| ms <= now_ms);
        if !next_due {
            continue;
        }
        let already_running = active.iter().any(|op| {
            matches!(str_field(op, "kind"), Some("scan" | "maintain"))
                && op.get("input").is_some_and(|inp| {
                    let cids = string_vec(inp.get("channelIds"));
                    cids.is_empty() || cids.iter().any(|id| id == cid)
                })
        });
        if !already_running {
            due_ids.push(cid.to_string());
        }
    }
    if !due_ids.is_empty() {
        let _ = op_start(
            store,
            "maintain",
            &json!({
                "requestId": format!("auto-maintain:{slot}"),
                "channelIds": due_ids,
            }),
        );
    }

    let maint_ms =
        (p.get("maintenanceHours").and_then(Value::as_f64).unwrap_or(6.0) * 3_600_000.0) as i64;
    let fresh: Vec<String> = store
        .list("channel")
        .into_iter()
        .filter(|c| {
            non_empty_str(c, "lastScanAt")
                .and_then(parse_iso_ms)
                .is_some_and(|ms| now_ms - ms < maint_ms)
        })
        .filter_map(|c| non_empty_str(&c, "id").map(String::from))
        .collect();
    let _ = maint_queue(store, allow_gateway_writes, &fresh, &format!("scheduled:{slot}"));

    if p.get("autoApply").and_then(Value::as_bool) == Some(true)
        && allow_gateway_writes
        && is_due(store, "grades", 60)?
    {
        gw_refresh_grades(store)?;
    }
    Ok(())
}

// --- Operation Queue Drain (operations.mjs drain) ---

pub async fn op_drain(
    store_mutex: &Arc<Mutex<Store>>,
    fetcher: &Arc<dyn Fetcher>,
    allow_gateway_writes: bool,
    running: &AtomicBool,
    closed: &AtomicBool,
) {
    if closed.load(AtomicOrdering::SeqCst) {
        return;
    }
    if running
        .compare_exchange(false, true, AtomicOrdering::SeqCst, AtomicOrdering::SeqCst)
        .is_err()
    {
        return;
    }
    struct Guard<'a>(&'a AtomicBool);
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            self.0.store(false, AtomicOrdering::SeqCst);
        }
    }
    let _guard = Guard(running);

    while !closed.load(AtomicOrdering::SeqCst) {
        let next_op = {
            let mut store = store_mutex.lock().unwrap();
            let mut found = store.list_operations_where(
                "AND json_extract(data,'$.state')='queued' ORDER BY rowid LIMIT 1",
                &[],
            );
            let Some(op) = found.pop() else {
                break;
            };
            let op_id = str_field(&op, "id").unwrap_or("").to_string();
            let mut ch = Map::new();
            ch.insert("state".to_string(), json!("running"));
            ch.insert("startedAt".to_string(), json!(now_iso()));
            match op_update(&mut store, &op_id, &ch) {
                Ok(updated) => updated,
                Err(_) => break,
            }
        };

        let op_id = str_field(&next_op, "id").unwrap_or("").to_string();
        let kind = str_field(&next_op, "kind").unwrap_or("").to_string();
        let inp = next_op.get("input").cloned().unwrap_or_else(|| json!({}));

        let make_progress = || {
            let st_mtx = Arc::clone(store_mutex);
            let oid = op_id.clone();
            move |changes: Map<String, Value>| {
                let mut store = st_mtx.lock().unwrap();
                let _ = op_update(&mut store, &oid, &changes);
            }
        };

        let res: Result<Value, Problem> = match kind.as_str() {
            "sync" => {
                let sid = str_field(&inp, "sourceId").unwrap_or("");
                let scope = non_empty_str(&inp, "scope").unwrap_or("all");
                let pid = non_empty_str(&inp, "previewId");
                let prog = make_progress();
                let mut init = Map::new();
                init.insert(
                    "stage".to_string(),
                    json!(if scope == "calls" {
                        "同步调用记录"
                    } else {
                        "同步来源资料与调用记录"
                    }),
                );
                prog(init);
                source_sync(store_mutex, fetcher.as_ref(), sid, scope, prog, pid).await
            }
            "check" => {
                let sid = str_field(&inp, "sourceId").unwrap_or("");
                source_check(store_mutex, fetcher.as_ref(), sid).await
            }
            "preview" => {
                let sid = str_field(&inp, "sourceId").unwrap_or("");
                source_preview(store_mutex, fetcher.as_ref(), sid).await
            }
            "maintain" => {
                maint_run(
                    store_mutex,
                    fetcher,
                    allow_gateway_writes,
                    &inp,
                    make_progress(),
                    &op_id,
                )
                .await
            }
            "scan" => run_scan(store_mutex, fetcher, &inp, make_progress()).await,
            "evaluate" => {
                eval_run(
                    store_mutex,
                    fetcher.as_ref(),
                    allow_gateway_writes,
                    &inp,
                    make_progress(),
                    &op_id,
                )
                .await
            }
            "apply" => {
                let oid = str_field(&inp, "offeringId").unwrap_or("");
                let force = inp.get("force").and_then(Value::as_bool) == Some(true);
                let automatic = inp.get("automatic").and_then(Value::as_bool) == Some(true);
                let prog = make_progress();
                let mut init = Map::new();
                init.insert(
                    "stage".to_string(),
                    json!("应用 New API 配置并回读"),
                );
                prog(init);
                gw_apply(
                    store_mutex,
                    fetcher.as_ref(),
                    allow_gateway_writes,
                    oid,
                    force,
                    automatic,
                )
                .await
            }
            _ => Err(Problem::new(400, "此操作类型尚未开放")),
        };

        let mut store = store_mutex.lock().unwrap();
        match res {
            Ok(val) => {
                if let Ok(cur_op) = store.require("operation", &op_id) {
                    if str_field(&cur_op, "state") == Some("running") {
                        let mut ch = Map::new();
                        ch.insert("state".to_string(), json!("succeeded"));
                        ch.insert("stage".to_string(), json!("已完成"));
                        ch.insert("result".to_string(), val);
                        ch.insert("finishedAt".to_string(), json!(now_iso()));
                        let _ = op_update(&mut store, &op_id, &ch);
                    }
                }
            }
            Err(err) => {
                let mut ch = Map::new();
                ch.insert("state".to_string(), json!("failed"));
                ch.insert("reason".to_string(), json!(err.formatted_message()));
                let code = if err.code.starts_with("http_") {
                    "operation_failed".to_string()
                } else {
                    err.code.clone()
                };
                ch.insert("code".to_string(), json!(code));
                if let Some(partial) = err
                    .details
                    .as_ref()
                    .and_then(|d| d.get("partialResult"))
                    .filter(|v| !v.is_null())
                {
                    ch.insert("result".to_string(), partial.clone());
                }
                ch.insert("finishedAt".to_string(), json!(now_iso()));
                let _ = op_update(&mut store, &op_id, &ch);
            }
        }
    }
}

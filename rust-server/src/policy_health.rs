use crate::canonical::{json_num, ms_to_iso, now_iso, parse_iso_ms};
use crate::channel_rules::{
    archive_label, archive_of, capabilities_of, is_internal, is_removed, is_truthy, non_empty_str,
    probe_block, str_field, string_vec, tags_of, usage_of,
};
use crate::domain::{clock_hm, next_reset, url_hostname, window_open};
use crate::errors::Problem;
use crate::store::Store;
use chrono::{DateTime, SecondsFormat, Utc};
use regex_lite::Regex;
use rusqlite::params;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::OnceLock;

const DAY_MS: i64 = 86_400_000;

pub fn default_policies() -> Value {
    json!({
        "enabled": false,
        "normalHours": 24,
        "maintenanceHours": 6,
        "closedHours": 24,
        "keyRetryHours": 168,
        "newModelsHours": 168,
        "archiveAfterDays": 14,
        "archiveReviewHours": 168,
        "maxCandidates": 3,
        "scanConcurrency": 5,
        "unstableSuccesses": 3,
        "smokeEnabled": false,
        "smokeMaxTokens": 2048,
        "maxEvaluationsPerDay": 30,
        "modelRules": [
            {
                "match": "gpt-5,gpt-6,claude-opus,claude-sonnet,claude-fable,kimi",
                "capabilityClass": "strong"
            },
            {
                "match": "deepseek,glm-5,minimax-m3",
                "capabilityClass": "execution"
            }
        ],
        "excludedModels": "mini,nano,haiku,embedding,rerank,image,video,audio,tts,whisper",
        "autoApply": false,
        "days": 7,
        "samples": 30,
        "good": 98,
        "warn": 95
    })
}

pub fn policies(store: &Store) -> Value {
    let mut base = default_policies().as_object().cloned().unwrap_or_default();
    if let Some(Value::Object(stored)) = store.setting("maintenancePolicy") {
        for (k, v) in stored {
            if k == "syncMinutes" || k == "callsMinutes" {
                continue;
            }
            base.insert(k, v);
        }
    }
    Value::Object(base)
}

pub fn current_balance(account: Option<&Value>, now: DateTime<Utc>) -> bool {
    let Some(acct) = account else {
        return false;
    };
    if acct
        .get("benefit")
        .and_then(|b| str_field(b, "balanceMode"))
        == Some("fixed_daily")
    {
        return true;
    }
    let has_bal = acct.get("balance").is_some_and(|v| !v.is_null());
    if !has_bal {
        return false;
    }
    let Some(at_ms) = non_empty_str(acct, "confirmedAt").and_then(parse_iso_ms) else {
        return false;
    };
    now.timestamp_millis() - at_ms < DAY_MS
}

pub fn entitlement(account: Option<&Value>, now: DateTime<Utc>) -> Value {
    let empty = Value::Object(Map::new());
    let acct = account.unwrap_or(&empty);
    let benefit = acct.get("benefit").unwrap_or(&empty);
    let timezone = non_empty_str(benefit, "tz").unwrap_or("Asia/Shanghai");
    let fixed_daily = str_field(benefit, "balanceMode") == Some("fixed_daily");
    let balance_opt: Option<f64> = if fixed_daily {
        benefit.get("dailyLimit").and_then(Value::as_f64)
    } else {
        acct.get("balance").and_then(Value::as_f64)
    };
    let balance_current = current_balance(account, now);
    let now_iso_str = now.to_rfc3339_opts(SecondsFormat::Millis, true);
    let expires_at: Option<String> = if fixed_daily {
        let reset_at = non_empty_str(benefit, "resetAt").unwrap_or("00:00");
        next_reset(&now_iso_str, timezone, reset_at).ok()
    } else {
        non_empty_str(acct, "validUntil").map(String::from)
    };
    let daily_expired = expires_at
        .as_deref()
        .and_then(parse_iso_ms)
        .is_some_and(|exp_ms| exp_ms <= now.timestamp_millis());

    let daily_pool = acct.get("dailyBalance").and_then(Value::as_f64);
    let long_pool = acct.get("longBalance").and_then(Value::as_f64);
    let has_pools = daily_pool.is_some() || long_pool.is_some();

    let daily_balance: Option<f64> = if fixed_daily {
        balance_opt
    } else if has_pools {
        daily_pool
    } else if str_field(acct, "quota") == Some("daily") {
        acct.get("balance").and_then(Value::as_f64)
    } else {
        None
    };
    let long_balance: Option<f64> = if fixed_daily {
        None
    } else if has_pools {
        long_pool
    } else if str_field(acct, "quota") != Some("daily") {
        acct.get("balance").and_then(Value::as_f64)
    } else {
        None
    };

    let daily_available =
        balance_current && !daily_expired && daily_balance.is_some_and(|b| b > 0.0);
    let long_available = balance_current && long_balance.is_some_and(|b| b > 0.0);

    let mut reasons: Vec<&str> = Vec::new();
    if balance_current
        && !daily_available
        && !long_available
        && (has_pools || balance_opt.is_some_and(|b| b <= 0.0))
    {
        reasons.push("余额耗尽");
    }
    if daily_expired && !long_available && str_field(acct, "quota") == Some("daily") {
        reasons.push("额度已到期");
    }
    let windows_slice = benefit.get("windows").and_then(Value::as_array).map(Vec::as_slice);
    if !window_open(windows_slice, timezone, now) {
        reasons.push("窗口关闭");
    }

    let available = reasons.is_empty();
    let availability = if !balance_current {
        "unknown"
    } else if !available {
        "unavailable"
    } else {
        "available"
    };

    let acct_enabled = acct.get("enabled").and_then(Value::as_bool) != Some(false);
    let merged = is_truthy(acct.get("mergedInto"));
    let is_daily = account.is_some() && acct_enabled && !merged && daily_available && expires_at.is_some();

    let out_daily_bal = if daily_expired {
        Value::Number(0.into())
    } else {
        daily_balance.map(json_num).unwrap_or(Value::Null)
    };
    let release_times = benefit
        .get("releaseTimes")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .or_else(|| {
            benefit
                .get("drops")
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
        })
        .cloned()
        .unwrap_or(Value::Null);
    let windows_val = benefit
        .get("windows")
        .filter(|v| v.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));

    json!({
        "available": available,
        "availability": availability,
        "reasons": reasons,
        "timezone": timezone,
        "balance": balance_opt.map(json_num).unwrap_or(Value::Null),
        "balanceBasis": if fixed_daily { "fixed_daily" } else { "observed" },
        "balanceCurrent": balance_current,
        "balanceObservedAt": if fixed_daily {
            Value::Null
        } else {
            non_empty_str(acct, "confirmedAt")
                .map(|s| Value::String(s.to_string()))
                .unwrap_or(Value::Null)
        },
        "unit": non_empty_str(acct, "unit").unwrap_or("待确认"),
        "expiresAt": expires_at,
        "daily": is_daily,
        "dailyBalance": out_daily_bal,
        "longBalance": long_balance.map(json_num).unwrap_or(Value::Null),
        "dailyLimit": benefit.get("dailyLimit").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null),
        "renewal": non_empty_str(benefit, "renewal"),
        "releaseTimes": release_times,
        "windows": windows_val,
    })
}

pub fn review_managed(store: &Store, c: &Value) -> bool {
    if probe_block(store, c, None).is_some() || usage_of(c) == "rp" {
        return false;
    }
    if let Some(site_id) = non_empty_str(c, "siteId") {
        if let Some(site) = store.get("site", site_id) {
            if site.get("removed").and_then(Value::as_bool) == Some(true)
                || is_truthy(site.get("mergedInto"))
            {
                return false;
            }
        }
    }
    if let Some(acct_id) = non_empty_str(c, "accountId") {
        if let Some(acct) = store.get("account", acct_id) {
            if acct.get("enabled").and_then(Value::as_bool) == Some(false) {
                return false;
            }
        }
    }
    if c.get("recoveryPolicy")
        .and_then(|rp| rp.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return false;
    }
    let mgmt = c.get("management");
    if mgmt.and_then(|m| m.get("fixed")).and_then(Value::as_bool) == Some(true)
        || mgmt
            .and_then(|m| m.get("manualOnly"))
            .and_then(Value::as_bool)
            == Some(true)
    {
        return false;
    }
    true
}

pub fn auto_scope(store: &Store, c: &Value) -> bool {
    review_managed(store, c)
        && usage_of(c) == "general"
        && capabilities_of(c).iter().any(|cap| cap == "text")
}

pub fn auto_managed(store: &Store, c: &Value) -> bool {
    policies(store)
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && str_field(c, "mode") == Some("auto")
        && auto_scope(store, c)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPref {
    pub proposed_class: String,
    pub rank: usize,
}

fn split_terms(text: &str) -> Vec<String> {
    text.split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn contains_word_token(haystack: &str, token: &str) -> bool {
    let bytes = haystack.as_bytes();
    let tok = token.as_bytes();
    if tok.is_empty() || tok.len() > bytes.len() {
        return false;
    }
    let is_sep = |b: u8| matches!(b, b'-' | b'_' | b'/' | b' ' | b'.');
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(token) {
        let idx = start + pos;
        let left_ok = idx == 0 || is_sep(bytes[idx - 1]);
        let right_idx = idx + tok.len();
        let right_ok = right_idx == bytes.len() || is_sep(bytes[right_idx]);
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

pub fn model_preference(model_id: &str, policy: &Value) -> Option<ModelPref> {
    let name = model_id.to_ascii_lowercase();
    let excluded = str_field(policy, "excludedModels").unwrap_or("");
    for term in split_terms(excluded) {
        let matched = if term == "mini" || term == "nano" {
            contains_word_token(&name, &term)
        } else {
            name.contains(&term)
        };
        if matched {
            return None;
        }
    }
    let rules = policy.get("modelRules").and_then(Value::as_array)?;
    for (idx, rule) in rules.iter().enumerate() {
        let m = str_field(rule, "match").unwrap_or("");
        if split_terms(m).iter().any(|t| name.contains(t)) {
            let cls = str_field(rule, "capabilityClass")
                .unwrap_or("unclassified")
                .to_string();
            return Some(ModelPref {
                proposed_class: cls,
                rank: idx,
            });
        }
    }
    None
}

pub fn verified(o: &Value, c: &Value) -> bool {
    let Some(v) = o.get("verification") else {
        return false;
    };
    if str_field(v, "result") != Some("success") || str_field(v, "quality") != Some("passed") {
        return false;
    }
    let v_conn = v.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
    let c_conn = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
    if v_conn != c_conn {
        return false;
    }
    if archive_of(c, None).iter().any(|r| r == "unstable") {
        let stable = v.get("stableSamples").and_then(Value::as_i64).unwrap_or(0);
        let req = v
            .get("requiredStableSamples")
            .and_then(Value::as_i64)
            .unwrap_or(3);
        if stable < req {
            return false;
        }
    }
    true
}

pub fn maintenance_status(
    store: &Store,
    c: &Value,
    blocked_override: Option<Option<&str>>,
    now_ms: i64,
) -> Value {
    let blocked: Option<String> = match blocked_override {
        Some(opt) => opt.map(String::from),
        None => probe_block(store, c, None).map(String::from),
    };
    let p = policies(store);
    let site = non_empty_str(c, "siteId").and_then(|id| store.get("site", id));
    let account = non_empty_str(c, "accountId").and_then(|id| store.get("account", id));
    let issues = archive_of(c, site.as_ref());
    let c_conn = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);

    let catalog = c.get("catalogObservation").filter(|cat| {
        cat.is_object()
            && cat
                .get("connectionVersion")
                .and_then(Value::as_i64)
                .unwrap_or(1)
                == c_conn
    });

    let hw_detail = c
        .get("healthWindows")
        .and_then(Value::as_object)
        .and_then(|hw| {
            hw.values().find(|w| {
                w.get("count").and_then(Value::as_i64).unwrap_or(0) > 0
                    && w.get("connectionVersion").and_then(Value::as_i64).unwrap_or(0) == c_conn
            })
        })
        .and_then(|w| non_empty_str(w, "detail"));

    let runtime_reason = if issues.is_empty() {
        c.get("runtimeIssue").and_then(|ri| non_empty_str(ri, "reason"))
    } else {
        None
    };
    let call_issue_reason = c.get("callIssue").and_then(|ci| {
        ci.as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| non_empty_str(ci, "reason"))
    });
    let mgmt_state = c.get("management").and_then(|m| str_field(m, "state"));
    let mgmt_reason = match mgmt_state {
        Some("maintenance") => Some("维护中"),
        Some("closed") => Some("网站关闭"),
        _ => None,
    };
    let cat_reason = catalog
        .filter(|cat| str_field(cat, "status") != Some("ok"))
        .map(|_| "模型目录检查未通过");

    let reason = hw_detail
        .or(runtime_reason)
        .or_else(|| non_empty_str(c, "availability"))
        .or(call_issue_reason)
        .or(mgmt_reason)
        .or(cat_reason)
        .unwrap_or("");

    let pending = !reason.is_empty()
        || !issues.is_empty()
        || catalog.is_some_and(|cat| str_field(cat, "status") != Some("ok"));

    let key_error = matches!(
        str_field(c, "credentialState"),
        Some("invalid" | "authentication_failed" | "missing_key")
    );
    let enabled = c.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let hours = if issues.iter().any(|x| x == "website") || mgmt_state == Some("closed") {
        p.get("closedHours").and_then(Value::as_f64).unwrap_or(24.0)
    } else if key_error {
        p.get("keyRetryHours").and_then(Value::as_f64).unwrap_or(168.0)
    } else if pending || !enabled {
        p.get("maintenanceHours").and_then(Value::as_f64).unwrap_or(6.0)
    } else {
        p.get("normalHours").and_then(Value::as_f64).unwrap_or(24.0)
    };

    let stale_catalog = c.get("catalogObservation").is_some_and(|cat| {
        cat.is_object()
            && cat
                .get("connectionVersion")
                .and_then(Value::as_i64)
                .unwrap_or(1)
                != c_conn
    });
    let last_check_at: Option<&str> = if stale_catalog {
        None
    } else {
        c.get("maintenance")
            .and_then(|m| non_empty_str(m, "lastScanAttemptAt"))
            .or_else(|| non_empty_str(c, "lastScanAt"))
    };

    let mut waiting_for: Option<String> = blocked.clone().or_else(|| {
        if c.get("recoveryPolicy")
            .and_then(|rp| rp.get("enabled"))
            .and_then(Value::as_bool)
            == Some(false)
        {
            Some("已关闭自动复查".to_string())
        } else {
            None
        }
    });

    let now_dt = DateTime::from_timestamp_millis(now_ms).unwrap_or_else(Utc::now);
    let rights = entitlement(account.as_ref(), now_dt);

    let cred_changed_ms = non_empty_str(c, "credentialChangedAt")
        .and_then(parse_iso_ms)
        .unwrap_or(0);
    let archived_ms = non_empty_str(c, "archivedAt")
        .or_else(|| c.get("curation").and_then(|cu| non_empty_str(cu, "at")))
        .and_then(parse_iso_ms)
        .unwrap_or(0);
    let account_condition_changed = cred_changed_ms > archived_ms;

    static BAN_RE: OnceLock<Regex> = OnceLock::new();
    let ban_text = [
        Some(reason),
        non_empty_str(c, "archiveNote"),
        account.as_ref().and_then(|a| non_empty_str(a, "status")),
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    let account_blocked = !account_condition_changed
        && issues.iter().any(|x| x == "invalid")
        && BAN_RE
            .get_or_init(|| Regex::new(r"封禁|已封|未注册|未登录").unwrap())
            .is_match(&ban_text);

    let rights_avail = rights.get("available").and_then(Value::as_bool).unwrap_or(false);
    let rights_pos_bal = rights
        .get("dailyBalance")
        .and_then(Value::as_f64)
        .is_some_and(|b| b > 0.0)
        || rights
            .get("longBalance")
            .and_then(Value::as_f64)
            .is_some_and(|b| b > 0.0);
    let js_ts = |opt: Option<&str>| -> Option<i64> {
        match opt {
            Some(s) => parse_iso_ms(s),
            None => Some(0),
        }
    };
    let confirmed_after_call = match (
        js_ts(account.as_ref().and_then(|a| non_empty_str(a, "confirmedAt"))),
        js_ts(
            non_empty_str(c, "callObservedAt")
                .or_else(|| non_empty_str(c, "observedAt"))
                .or_else(|| non_empty_str(c, "lastSeen")),
        ),
    ) {
        (Some(a_ms), Some(c_ms)) => a_ms > c_ms,
        _ => false,
    };
    let balance_waiting = issues.iter().any(|x| x == "balance")
        && !(rights_avail && rights_pos_bal && confirmed_after_call);

    if waiting_for.is_none() && account_blocked {
        waiting_for = Some("等待账号条件变化".to_string());
    }
    if waiting_for.is_none() && balance_waiting {
        waiting_for = Some("等待确认额度补充".to_string());
    }

    let archive_review_h = p
        .get("archiveReviewHours")
        .and_then(Value::as_f64)
        .unwrap_or(168.0);
    let key_retry_h = p
        .get("keyRetryHours")
        .and_then(Value::as_f64)
        .unwrap_or(168.0);
    let check_hours = if is_truthy(c.get("autoArchive")) {
        hours.max(archive_review_h)
    } else if issues.iter().any(|x| x == "invalid") {
        key_retry_h
    } else {
        hours
    };

    let last_ms = last_check_at.and_then(parse_iso_ms).unwrap_or(0);
    let mut due = now_ms.max(last_ms + (check_hours * 3_600_000.0) as i64);

    if issues.is_empty() {
        if let Some(fc) = c.get("maintenance").and_then(|m| m.get("failureChecks")) {
            if fc.get("count").and_then(Value::as_i64) == Some(1) {
                if let Some(fc_at) = non_empty_str(fc, "at").and_then(parse_iso_ms) {
                    due = now_ms.max(fc_at + 5 * 60_000);
                }
            }
        }
    }

    static LIMIT_RE: OnceLock<Regex> = OnceLock::new();
    let limit_text = [Some(reason), call_issue_reason]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let limited = c
        .get("catalogObservation")
        .and_then(|cat| str_field(cat, "status"))
        == Some("rate_limited")
        || LIMIT_RE
            .get_or_init(|| Regex::new(r"(?i)限流|429|rate.limit").unwrap())
            .is_match(&limit_text);

    let release_times: Vec<String> = account
        .as_ref()
        .and_then(|a| a.get("benefit"))
        .and_then(|b| b.get("releaseTimes"))
        .map(|v| string_vec(Some(v)))
        .unwrap_or_default();
    let rights_reasons = string_vec(rights.get("reasons"));
    let window_closed = rights_reasons.iter().any(|r| r == "窗口关闭");
    let retry_ms = non_empty_str(c, "retryAt").and_then(parse_iso_ms);
    let earliest = if limited {
        if let Some(rm) = retry_ms {
            now_ms.max(rm)
        } else {
            now_ms
        }
    } else {
        now_ms
    };

    if (limited && !release_times.is_empty()) || window_closed {
        let starts: Vec<String> = if window_closed {
            account
                .as_ref()
                .and_then(|a| a.get("benefit"))
                .and_then(|b| b.get("windows"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|w| non_empty_str(w, "start").map(String::from))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            release_times
        };
        let tz = str_field(&rights, "timezone").unwrap_or("Asia/Shanghai");
        let mut at = (earliest / 60_000) * 60_000 + 60_000;
        let limit_at = now_ms + 49 * 3_600_000;
        while at < limit_at {
            if let Some(dt) = DateTime::from_timestamp_millis(at) {
                let hm = clock_hm(dt, tz);
                if starts.iter().any(|s| s == &hm) {
                    due = at;
                    break;
                }
            }
            at += 60_000;
        }
    } else if limited && retry_ms.is_some() {
        due = earliest;
    }

    let policy_enabled = p.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let next_check_at = if waiting_for.is_none() && policy_enabled {
        Some(ms_to_iso(due))
    } else {
        None
    };

    if waiting_for.is_none() && non_empty_str(c, "credentialId").is_none() {
        waiting_for = Some("等待补 key；仍按周期检查网站".to_string());
    }
    if waiting_for.is_none() && !rights_avail {
        waiting_for = Some(rights_reasons.join("、"));
    }
    if waiting_for.is_none() && key_error {
        waiting_for = Some("key 检查未通过，按周期复查".to_string());
    }

    let usage = usage_of(c);
    let validation_waiting_for = if matches!(usage, "image" | "video") {
        Some("等待 image-caption 生成验证适配")
    } else if usage == "rp" {
        Some("等待酒馆插件任务适配")
    } else {
        None
    };

    let observed_at = non_empty_str(c, "callObservedAt")
        .or_else(|| c.get("callIssue").and_then(|ci| non_empty_str(ci, "at")))
        .or_else(|| non_empty_str(c, "observedAt"));

    let state = if blocked.is_some() {
        "excluded"
    } else if !policy_enabled {
        "disabled"
    } else if waiting_for.is_some() {
        "waiting"
    } else {
        "scheduled"
    };

    let recovery_enabled = c
        .get("recoveryPolicy")
        .and_then(|rp| rp.get("enabled"))
        .and_then(Value::as_bool)
        != Some(false);

    json!({
        "pending": pending,
        "archiveReasons": issues,
        "checkHours": json_num(check_hours),
        "metadataAllowed": blocked.is_none() && recovery_enabled && !account_blocked && !balance_waiting,
        "validationWaitingFor": validation_waiting_for,
        "reason": reason,
        "observedAt": observed_at,
        "lastCheckAt": last_check_at,
        "nextCheckAt": next_check_at,
        "waitingFor": waiting_for,
        "state": state,
    })
}

// --- failure-window.mjs ---

pub struct FailureEvidence<'a> {
    pub id: &'a str,
    pub source: &'a str,
    pub at: &'a str,
    pub reason: &'a str,
    pub detail: &'a str,
    pub first_failure_at: Option<&'a str>,
}

pub fn observe_failure(
    store: &mut Store,
    kind: &str,
    id: &str,
    scope: &str,
    ev: &FailureEvidence<'_>,
) -> Result<Option<Value>, Problem> {
    let value = store.require(kind, id)?;
    let version = value
        .get("connectionVersion")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let previous = value
        .get("healthWindows")
        .and_then(|hw| hw.get(scope))
        .filter(|old| old.get("connectionVersion").and_then(Value::as_i64) == Some(version))
        .cloned();

    let Some(at_ms) = parse_iso_ms(ev.at) else {
        return Ok(previous);
    };
    if at_ms > Utc::now().timestamp_millis() + 60_000 {
        return Ok(previous);
    }
    if let Some(prev) = &previous {
        if str_field(prev, "evidenceId") == Some(ev.id) {
            return Ok(previous);
        }
        if let Some(prev_at) = non_empty_str(prev, "at").and_then(parse_iso_ms) {
            if at_ms <= prev_at {
                return Ok(previous);
            }
        }
    }

    let seed_ms = ev.first_failure_at.and_then(parse_iso_ms);
    let prev_count = previous
        .as_ref()
        .and_then(|p| p.get("count"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let first_failure_at = if prev_count > 0 {
        previous
            .as_ref()
            .and_then(|p| non_empty_str(p, "firstFailureAt"))
            .unwrap_or(ev.at)
            .to_string()
    } else if let (Some(s_ms), Some(s_str)) = (seed_ms, ev.first_failure_at) {
        if s_ms <= at_ms {
            s_str.to_string()
        } else {
            ev.at.to_string()
        }
    } else {
        ev.at.to_string()
    };

    let base_count = if prev_count > 0 {
        prev_count
    } else if seed_ms.is_some_and(|s_ms| s_ms < at_ms) {
        1
    } else {
        0
    };

    let window = json!({
        "at": ev.at,
        "connectionVersion": version,
        "firstFailureAt": first_failure_at,
        "count": base_count + 1,
        "reason": ev.reason,
        "detail": ev.detail,
        "evidenceId": ev.id,
    });

    let mut hw = value
        .get("healthWindows")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    hw.insert(scope.to_string(), window.clone());
    let mut map = value.as_object().cloned().unwrap_or_default();
    map.insert("healthWindows".to_string(), Value::Object(hw));
    store.put(kind, Value::Object(map))?;
    Ok(Some(window))
}

pub fn observe_success(
    store: &mut Store,
    kind: &str,
    id: &str,
    scope: &str,
    at: &str,
) -> Result<bool, Problem> {
    let value = store.require(kind, id)?;
    let Some(at_ms) = parse_iso_ms(at) else {
        return Ok(false);
    };
    if at_ms > Utc::now().timestamp_millis() + 60_000 {
        return Ok(false);
    }
    if let Some(old) = value.get("healthWindows").and_then(|hw| hw.get(scope)) {
        if let Some(old_ms) = non_empty_str(old, "at").and_then(parse_iso_ms) {
            let old_count = old.get("count").and_then(Value::as_i64).unwrap_or(-1);
            if at_ms < old_ms || (at_ms == old_ms && old_count == 0) {
                return Ok(false);
            }
        }
    }
    let version = value
        .get("connectionVersion")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let mut hw = value
        .get("healthWindows")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    hw.insert(
        scope.to_string(),
        json!({
            "at": at,
            "count": 0,
            "connectionVersion": version,
        }),
    );
    let mut map = value.as_object().cloned().unwrap_or_default();
    map.insert("healthWindows".to_string(), Value::Object(hw));
    store.put(kind, Value::Object(map))?;
    Ok(true)
}

pub fn mature_failure(store: &Store, window: Option<&Value>, now_ms: i64) -> bool {
    let Some(w) = window else {
        return false;
    };
    let days = policies(store)
        .get("archiveAfterDays")
        .and_then(Value::as_i64)
        .unwrap_or(14);
    let count = w.get("count").and_then(Value::as_i64).unwrap_or(0);
    let Some(at_ms) = non_empty_str(w, "at").and_then(parse_iso_ms) else {
        return false;
    };
    let Some(first_ms) = non_empty_str(w, "firstFailureAt").and_then(parse_iso_ms) else {
        return false;
    };
    count > 1 && at_ms <= now_ms && (at_ms - first_ms) >= days * DAY_MS
}

pub fn archive_review_hours(store: &Store) -> i64 {
    policies(store)
        .get("archiveReviewHours")
        .and_then(Value::as_i64)
        .unwrap_or(168)
}

// --- checkin-health.mjs ---

pub fn confirmed_checkin(event: &Value) -> bool {
    let res = str_field(event, "result").unwrap_or("");
    let reason = str_field(event, "reason").unwrap_or("");
    matches!(res, "成功" | "已签到") || (res == "未执行" && reason == "already_checked_today")
}

fn checkin_failure_reason(event: &Value) -> Option<&'static str> {
    let res = str_field(event, "result").unwrap_or("");
    let reason = str_field(event, "reason").unwrap_or("");
    if matches!(
        reason,
        "account_disabled"
            | "auto_checkin_disabled"
            | "center_archived"
            | "no_provider"
            | "no_selected_method"
            | "balance_threshold"
            | "cancelled"
    ) {
        return None;
    }
    if res == "需登录" || matches!(reason, "authentication_required" | "permission_denied") {
        return Some("invalid");
    }
    if matches!(
        reason,
        "source_unavailable" | "network_error" | "upstream_error" | "timeout"
    ) {
        return Some("website");
    }
    if matches!(reason, "quota_exhausted" | "insufficient_balance") {
        return Some("balance");
    }
    if matches!(res, "失败" | "待确认" | "需人工操作" | "无法签到") {
        return Some("maintenance");
    }
    None
}

pub fn observe_checkin_health(
    store: &mut Store,
    account_id: &str,
    event: &Value,
    apply: bool,
) -> Result<(), Problem> {
    let account = store.require("account", account_id)?;
    if is_truthy(account.get("mergedInto")) {
        return Ok(());
    }
    let occurred_at = str_field(event, "occurredAt").unwrap_or("");
    if confirmed_checkin(event) {
        let updated = observe_success(store, "account", account_id, "checkin", occurred_at)?;
        let active_arch = account
            .get("checkinArchive")
            .and_then(|ca| ca.get("active"))
            .and_then(Value::as_bool)
            == Some(true);
        if updated && active_arch {
            let current = store.require("account", account_id)?;
            let mut ca = current
                .get("checkinArchive")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            ca.insert("active".to_string(), json!(false));
            ca.insert("recoveredAt".to_string(), json!(occurred_at));
            let mut map = current.as_object().cloned().unwrap_or_default();
            map.insert("checkinArchive".to_string(), Value::Object(ca));
            store.put("account", Value::Object(map))?;
            store.action(
                account_id,
                &json!({
                    "kind": "checkin_recovered",
                    "result": "confirmed",
                    "occurredAt": occurred_at,
                }),
            )?;
        }
        return Ok(());
    }
    let Some(reason) = checkin_failure_reason(event) else {
        return Ok(());
    };
    let ev_id = str_field(event, "eventId").unwrap_or("");
    let res = str_field(event, "result").unwrap_or("");
    let ev_reason = non_empty_str(event, "reason").unwrap_or("签到未确认");
    let detail = format!("{res}：{ev_reason}");
    observe_failure(
        store,
        "account",
        account_id,
        "checkin",
        &FailureEvidence {
            id: ev_id,
            source: "checkin",
            at: occurred_at,
            reason,
            detail: &detail,
            first_failure_at: None,
        },
    )?;
    if apply {
        reconcile_checkin_archive(store, account_id)?;
    }
    Ok(())
}

fn reconcile_checkin_archive(store: &mut Store, id: &str) -> Result<(), Problem> {
    let account = store.require("account", id)?;
    let policy_on = store
        .setting("maintenancePolicy")
        .and_then(|p| p.get("enabled").and_then(Value::as_bool))
        .unwrap_or(false);
    if !policy_on {
        return Ok(());
    }
    let obs = account.get("sourceObservation");
    if account.get("enabled").and_then(Value::as_bool) == Some(false)
        || obs.and_then(|o| o.get("enabled")).and_then(Value::as_bool) == Some(false)
        || obs.and_then(|o| o.get("present")).and_then(Value::as_bool) == Some(false)
        || obs
            .and_then(|o| o.get("checkin"))
            .and_then(|c| c.get("enabled"))
            .and_then(Value::as_bool)
            == Some(false)
        || account.get("checkinEnabled").and_then(Value::as_bool) == Some(false)
        || is_truthy(account.get("mergedInto"))
    {
        return Ok(());
    }
    let window = account.get("healthWindows").and_then(|hw| hw.get("checkin"));
    let now_ms = Utc::now().timestamp_millis();
    if !mature_failure(store, window, now_ms) {
        return Ok(());
    }
    let Some(w) = window else {
        return Ok(());
    };
    let w_reason = str_field(w, "reason").unwrap_or("maintenance");
    let prev_active = account
        .get("checkinArchive")
        .and_then(|ca| ca.get("active"))
        .and_then(Value::as_bool)
        == Some(true);
    if prev_active
        && account
            .get("checkinArchive")
            .and_then(|ca| str_field(ca, "reason"))
            == Some(w_reason)
    {
        return Ok(());
    }
    let now_str = now_iso();
    let at_val = if prev_active {
        account
            .get("checkinArchive")
            .and_then(|ca| non_empty_str(ca, "at"))
            .unwrap_or(&now_str)
            .to_string()
    } else {
        now_str
    };
    let review_at = ms_to_iso(now_ms + archive_review_hours(store) * 3_600_000);
    let first_fail = str_field(w, "firstFailureAt").unwrap_or("");
    let last_fail = str_field(w, "at").unwrap_or("");
    let detail = str_field(w, "detail").unwrap_or("");

    let mut map = account.as_object().cloned().unwrap_or_default();
    map.insert(
        "checkinArchive".to_string(),
        json!({
            "active": true,
            "reason": w_reason,
            "label": archive_label(w_reason),
            "detail": detail,
            "firstFailureAt": first_fail,
            "lastFailureAt": last_fail,
            "at": at_val,
            "reviewAt": review_at,
        }),
    );
    store.put("account", Value::Object(map))?;
    store.action(
        id,
        &json!({
            "kind": "checkin_archived",
            "reason": w_reason,
            "firstFailureAt": first_fail,
            "result": "automatic_execution_paused",
        }),
    )?;
    Ok(())
}

pub fn reconcile_checkin_archives(store: &mut Store) -> Result<(), Problem> {
    let policy_on = store
        .setting("maintenancePolicy")
        .and_then(|p| p.get("enabled").and_then(Value::as_bool))
        .unwrap_or(false);
    if !policy_on {
        return Ok(());
    }
    if store.setting("migration:checkin-health-window-v1").is_none() {
        for account in store.list("account") {
            let Some(mut hw) = account
                .get("healthWindows")
                .and_then(Value::as_object)
                .cloned()
            else {
                continue;
            };
            if hw.shift_remove("checkin").is_some() {
                let mut map = account.as_object().cloned().unwrap_or_default();
                map.insert("healthWindows".to_string(), Value::Object(hw));
                store.put("account", Value::Object(map))?;
            }
        }
        let rows: Vec<(String, String, String, String)> = {
            let mut stmt = store
                .db
                .prepare(
                    "SELECT id,account_id,occurred_at,data FROM events WHERE json_extract(data,'$.kind')='checkin' ORDER BY occurred_at,id",
                )
                .map_err(Problem::internal)?;
            let iter = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .map_err(Problem::internal)?;
            iter.flatten().collect()
        };
        for (ev_id, acct_id, occ_at, data_str) in rows {
            if store.get("account", &acct_id).is_none() {
                continue;
            }
            if let Ok(mut ev) = serde_json::from_str::<Value>(&data_str) {
                if let Some(m) = ev.as_object_mut() {
                    m.insert("occurredAt".to_string(), Value::String(occ_at));
                    m.insert("eventId".to_string(), Value::String(ev_id));
                }
                observe_checkin_health(store, &acct_id, &ev, false)?;
            }
        }
        store.set_setting("migration:checkin-health-window-v1", &json!(now_iso()))?;
    }
    let ids: Vec<String> = store
        .list("account")
        .into_iter()
        .filter_map(|a| non_empty_str(&a, "id").map(String::from))
        .collect();
    for id in ids {
        reconcile_checkin_archive(store, &id)?;
    }
    Ok(())
}

pub fn checkin_execution_policy(store: &Store, source: &str) -> Value {
    let hours = archive_review_hours(store);
    let accounts: Vec<Value> = store
        .list("account")
        .into_iter()
        .filter(|a| {
            !is_truthy(a.get("mergedInto"))
                && (a
                    .get("sourceObservation")
                    .and_then(|o| str_field(o, "source"))
                    == Some(source)
                    || str_field(a, "source") == Some(source))
                && a.get("checkinArchive")
                    .and_then(|ca| ca.get("active"))
                    .and_then(Value::as_bool)
                    == Some(true)
        })
        .filter_map(|a| {
            let ext_id = a
                .get("sourceObservation")
                .and_then(|o| non_empty_str(o, "externalId"))
                .or_else(|| non_empty_str(&a, "sourceId"))?;
            let ca = a.get("checkinArchive")?;
            Some(json!({
                "accountId": ext_id,
                "reason": ca.get("reason"),
                "detail": ca.get("detail"),
                "archivedAt": ca.get("at"),
                "reviewAt": ca.get("reviewAt"),
            }))
        })
        .collect();
    json!({
        "generatedAt": now_iso(),
        "reviewHours": hours,
        "accounts": accounts,
    })
}

// --- channel-health.mjs ---

const NON_QUALITY_ERRORS: &[&str] = &["rate", "quota", "account", "input", "cancelled"];

pub fn managed_health(store: &Store, c: &Value) -> bool {
    policies(store)
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && review_managed(store, c)
}

pub fn observe_channel_success(
    store: &mut Store,
    channel_id: &str,
    at: &str,
) -> Result<(), Problem> {
    for scope in ["scan", "task", "calls"] {
        observe_success(store, "channel", channel_id, scope, at)?;
    }
    let c = store.require("channel", channel_id)?;
    if let Some(fc_at) = c
        .get("maintenance")
        .and_then(|m| m.get("failureChecks"))
        .and_then(|fc| non_empty_str(fc, "at"))
    {
        if let (Some(at_ms), Some(fc_ms)) = (parse_iso_ms(at), parse_iso_ms(fc_at)) {
            if at_ms >= fc_ms {
                let mut maint = c
                    .get("maintenance")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                maint.insert("failureChecks".to_string(), Value::Null);
                let mut map = c.as_object().cloned().unwrap_or_default();
                map.insert("maintenance".to_string(), Value::Object(maint));
                store.put("channel", Value::Object(map))?;
            }
        }
    }
    Ok(())
}

pub fn archive_channel(
    store: &mut Store,
    channel_id: &str,
    reason: &str,
    ev_id: &str,
    ev_source: &str,
    ev_at: &str,
    ev_note: &str,
) -> Result<bool, Problem> {
    let c = store.require("channel", channel_id)?;
    if !managed_health(store, &c) {
        return Ok(false);
    }
    let first_at_owned = if reason == "website" {
        c.get("maintenance")
            .and_then(|m| m.get("failureChecks"))
            .and_then(|fc| non_empty_str(fc, "firstAt"))
            .map(String::from)
    } else {
        None
    };
    let window = observe_failure(
        store,
        "channel",
        channel_id,
        ev_source,
        &FailureEvidence {
            id: ev_id,
            source: ev_source,
            at: ev_at,
            reason,
            detail: ev_note,
            first_failure_at: first_at_owned.as_deref(),
        },
    )?;
    if !mature_failure(store, window.as_ref(), Utc::now().timestamp_millis()) {
        return Ok(false);
    }
    let Some(w) = window else {
        return Ok(false);
    };
    let win_reason = str_field(&w, "reason").unwrap_or(reason);
    let win_ev_id = str_field(&w, "evidenceId").unwrap_or(ev_id);
    let win_at = str_field(&w, "at").unwrap_or(ev_at);
    let win_detail = str_field(&w, "detail").unwrap_or(ev_note);
    let win_first = str_field(&w, "firstFailureAt").unwrap_or(win_at);

    let c = store.require("channel", channel_id)?;
    if !managed_health(store, &c) || (!archive_of(&c, None).is_empty() && !is_truthy(c.get("autoArchive")))
    {
        return Ok(false);
    }
    if c.get("autoArchive")
        .and_then(|aa| str_field(aa, "evidenceId"))
        == Some(win_ev_id)
        && str_field(&c, "archiveReason") == Some(win_reason)
    {
        return Ok(false);
    }

    let c_ver = c.get("version").and_then(Value::as_i64).unwrap_or(1);
    let c_conn = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
    let archived_at = non_empty_str(&c, "archivedAt").unwrap_or(win_at);
    let mut mgmt = c
        .get("management")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    mgmt.insert(
        "state".to_string(),
        Value::String(
            if win_reason == "website" {
                "closed"
            } else {
                "maintenance"
            }
            .to_string(),
        ),
    );
    let mut rp = c
        .get("recoveryPolicy")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    rp.insert("enabled".to_string(), json!(true));

    let mut changes = Map::new();
    changes.insert("enabled".to_string(), json!(false));
    changes.insert("archiveReason".to_string(), json!(win_reason));
    changes.insert("availability".to_string(), json!(archive_label(win_reason)));
    changes.insert("archiveNote".to_string(), json!(win_detail));
    changes.insert("archivedAt".to_string(), json!(archived_at));
    changes.insert("management".to_string(), Value::Object(mgmt));
    changes.insert("recoveryPolicy".to_string(), Value::Object(rp));
    changes.insert(
        "autoArchive".to_string(),
        json!({
            "reason": win_reason,
            "evidenceId": win_ev_id,
            "source": ev_source,
            "at": win_at,
            "connectionVersion": c_conn,
            "firstFailureAt": win_first,
            "lastFailureAt": win_at,
        }),
    );
    store.update("channel", channel_id, c_ver, &changes)?;
    Ok(true)
}

pub fn observe_scan_health(store: &mut Store, scan: &Value) -> Result<bool, Problem> {
    static MAINT_MSG_RE: OnceLock<Regex> = OnceLock::new();
    let mut changed = false;
    let scanned_at = str_field(scan, "scannedAt").unwrap_or("");
    let website = scan.get("website");
    let catalogs = scan
        .get("channelCatalogs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for catalog in catalogs {
        let Some(cid) = non_empty_str(&catalog, "channelId") else {
            continue;
        };
        let c = store.require("channel", cid)?;
        let c_conn = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
        let cat_conn = catalog
            .get("connectionVersion")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        if !managed_health(store, &c) || cat_conn != c_conn {
            continue;
        }
        let text = str_field(&catalog, "message").unwrap_or("");
        let cat_status = str_field(&catalog, "status").unwrap_or("");
        let ev_id = format!("scan:{scanned_at}:{cid}");

        let mut issue: Option<(&str, String)> = None;
        if MAINT_MSG_RE
            .get_or_init(|| Regex::new(r"(?i)maintenance|维护中|暂停服务|暂停运营").unwrap())
            .is_match(text)
        {
            issue = Some(("maintenance", format!("站方返回维护状态：{text}")));
        } else if cat_status == "missing_key"
            && !is_truthy(c.get("gateway"))
            && !is_truthy(c.get("nativeCredentialRef"))
        {
            issue = Some(("invalid", "未保存可用于调用的 key，等待补充".to_string()));
        } else if cat_status == "login_required"
            && !tags_of(&c).iter().any(|t| t == "client_restricted")
        {
            issue = Some(("invalid", format!("调用凭据被拒绝：{text}")));
        } else {
            let web_status = website.and_then(|w| str_field(w, "status")).unwrap_or("");
            let web_http = website
                .and_then(|w| w.get("httpStatus"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let cat_http = catalog
                .get("httpStatus")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let web_down = web_status == "unreachable" || web_http >= 404;
            let api_down = matches!(cat_status, "network_error" | "timeout")
                || cat_http >= 404
                || (cat_status == "unsupported" && web_down);
            if web_down && api_down {
                let old_fc = c.get("maintenance").and_then(|m| m.get("failureChecks"));
                let same_ver = old_fc
                    .and_then(|o| o.get("connectionVersion"))
                    .and_then(Value::as_i64)
                    == Some(c_conn);
                let first_at = if same_ver {
                    old_fc
                        .and_then(|o| non_empty_str(o, "firstAt").or_else(|| non_empty_str(o, "at")))
                        .unwrap_or(scanned_at)
                        .to_string()
                } else {
                    scanned_at.to_string()
                };
                let count = if same_ver {
                    let prev_c = old_fc
                        .and_then(|o| o.get("count"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let diff = i64::from(old_fc.and_then(|o| str_field(o, "at")) != Some(scanned_at));
                    prev_c + diff
                } else {
                    1
                };
                let mut maint = c
                    .get("maintenance")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                maint.insert(
                    "failureChecks".to_string(),
                    json!({
                        "count": count,
                        "at": scanned_at,
                        "firstAt": first_at,
                        "connectionVersion": c_conn,
                    }),
                );
                let mut map = c.as_object().cloned().unwrap_or_default();
                map.insert("maintenance".to_string(), Value::Object(maint));
                store.put("channel", Value::Object(map))?;

                let web_disp = if web_http > 0 {
                    web_http.to_string()
                } else {
                    "连接失败".to_string()
                };
                let api_disp = if cat_http > 0 {
                    cat_http.to_string()
                } else {
                    "连接失败".to_string()
                };
                issue = Some((
                    "website",
                    format!("网站与 API 均不可访问（网站 {web_disp}，API {api_disp}）"),
                ));
            } else if api_down {
                let msg = if !text.is_empty() { text } else { cat_status };
                issue = Some(("call", format!("网站可访问，但 API 持续无响应（{msg}）")));
            } else if is_truthy(c.get("maintenance").and_then(|m| m.get("failureChecks")))
                && cat_status == "ok"
            {
                let mut maint = c
                    .get("maintenance")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                maint.insert("failureChecks".to_string(), Value::Null);
                let mut map = c.as_object().cloned().unwrap_or_default();
                map.insert("maintenance".to_string(), Value::Object(maint));
                store.put("channel", Value::Object(map))?;
            }
        }

        if let Some((iss_reason, iss_note)) = issue {
            if archive_channel(store, cid, iss_reason, &ev_id, "scan", scanned_at, &iss_note)? {
                changed = true;
            }
        } else if cat_status == "ok" {
            observe_success(store, "channel", cid, "scan", scanned_at)?;
        }
    }
    Ok(changed)
}

pub fn routable_models(store: &Store, c: &Value) -> Vec<String> {
    let cid = str_field(c, "id").unwrap_or("");
    let c_conn = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
    string_vec(c.get("models"))
        .into_iter()
        .filter(|model| {
            let oid = format!("{cid}:{model}");
            let Some(off) = store.get("offering", &oid) else {
                return true;
            };
            let Some(health) = off.get("health") else {
                return true;
            };
            let blocked = health.get("blocked").and_then(Value::as_bool).unwrap_or(false);
            let h_conn = health.get("connectionVersion").and_then(Value::as_i64).unwrap_or(0);
            !blocked || h_conn != c_conn
        })
        .collect()
}

fn reconcile_blocked_models(
    store: &mut Store,
    c: &Value,
    ev_id: &str,
    ev_source: &str,
    ev_at: &str,
    ev_reason: &str,
) -> Result<bool, Problem> {
    let models = string_vec(c.get("models"));
    if models.is_empty() || !routable_models(store, c).is_empty() {
        return Ok(false);
    }
    let cid = str_field(c, "id").unwrap_or("");
    let healths: Vec<Option<Value>> = models
        .iter()
        .map(|m| {
            store
                .get("offering", &format!("{cid}:{m}"))
                .and_then(|o| o.get("health").cloned())
        })
        .collect();
    let reason = if healths
        .iter()
        .any(|h| h.as_ref().and_then(|v| str_field(v, "failureType")) == Some("invalid"))
    {
        "invalid"
    } else if healths
        .iter()
        .any(|h| h.as_ref().and_then(|v| str_field(v, "failureType")) == Some("unstable"))
    {
        "unstable"
    } else {
        "call"
    };
    let note = format!("启用模型均不可用：{}；{}", models.join("、"), ev_reason);
    archive_channel(store, cid, reason, ev_id, ev_source, ev_at, &note)
}

pub fn observe_task_health(
    store: &mut Store,
    offering: &Value,
    verification: &Value,
) -> Result<bool, Problem> {
    let cid = str_field(offering, "channelId").unwrap_or("");
    let oid = str_field(offering, "id").unwrap_or("");
    let c = store.require("channel", cid)?;
    let c_conn = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
    let v_conn = verification
        .get("connectionVersion")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    if !managed_health(store, &c) || v_conn != c_conn {
        return Ok(false);
    }
    let Some(task_id) = non_empty_str(verification, "operationId")
        .or_else(|| non_empty_str(verification, "runId"))
    else {
        return Ok(false);
    };
    let current = store.require("offering", oid)?;
    if current
        .get("health")
        .and_then(|h| str_field(h, "lastTaskId"))
        == Some(task_id)
    {
        return Ok(false);
    }
    let mut next = current
        .get("health")
        .filter(|h| h.get("connectionVersion").and_then(Value::as_i64) == Some(c_conn))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let v_at = str_field(verification, "at").unwrap_or("");
    let v_reason = str_field(verification, "reason").unwrap_or("");
    let v_err_type = str_field(verification, "errorType").unwrap_or("");
    let v_res = str_field(verification, "result").unwrap_or("");
    let v_qual = str_field(verification, "quality").unwrap_or("");

    next.insert("connectionVersion".to_string(), json!(c_conn));
    next.insert("lastTaskId".to_string(), json!(task_id));
    next.insert("at".to_string(), json!(v_at));

    static BANNED_RE: OnceLock<Regex> = OnceLock::new();
    let banned = v_err_type == "account"
        && BANNED_RE
            .get_or_init(|| Regex::new(r"(?i)封禁|未注册|account.*banned").unwrap())
            .is_match(v_reason);

    if v_res == "success" && v_qual == "passed" {
        observe_channel_success(store, cid, v_at)?;
        next.insert("taskFailures".to_string(), json!(0));
        next.insert("failedRounds".to_string(), json!([]));
        next.insert("hadSuccess".to_string(), json!(true));
        next.insert("lastTaskSuccessAt".to_string(), json!(v_at));
    } else if v_res == "failure"
        && (!NON_QUALITY_ERRORS.contains(&v_err_type) || banned)
    {
        let round = non_empty_str(verification, "operationId")
            .and_then(|op_id| store.get("operation", op_id))
            .and_then(|op| {
                op.get("input")
                    .and_then(|inp| non_empty_str(inp, "parentId"))
                    .map(String::from)
            })
            .unwrap_or_else(|| task_id.to_string());

        let mut rounds = string_vec(next.get("failedRounds"));
        if !rounds.contains(&round) {
            rounds.push(round);
        }
        if rounds.len() > 3 {
            rounds = rounds.split_off(rounds.len() - 3);
        }
        let failures = next
            .get("taskFailures")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            + 1;
        let invalid = (v_err_type == "key"
            && !tags_of(&c).iter().any(|t| t == "client_restricted"))
            || banned;
        static RETIRED_RE: OnceLock<Regex> = OnceLock::new();
        let retired = verification.get("httpStatus").and_then(Value::as_i64) == Some(410)
            || RETIRED_RE
                .get_or_init(|| Regex::new(r"(?i)旧接口.*停用|接口已停用|endpoint.*retired").unwrap())
                .is_match(v_reason);
        let had_success = next
            .get("hadSuccess")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || current.get("lastPassedVerification").is_some_and(|lpv| {
                lpv.get("connectionVersion")
                    .and_then(Value::as_i64)
                    .unwrap_or(1)
                    == c_conn
            });
        let unstable = had_success && rounds.len() >= 2;
        let prev_blocked = next
            .get("blocked")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let blocked = prev_blocked || invalid || retired || unstable || failures >= 3;
        let failure_type = if invalid {
            "invalid"
        } else if unstable {
            "unstable"
        } else {
            "call"
        };
        next.insert("taskFailures".to_string(), json!(failures));
        next.insert("failedRounds".to_string(), json!(rounds));
        next.insert("blocked".to_string(), json!(blocked));
        next.insert("failureType".to_string(), json!(failure_type));
        next.insert(
            "reason".to_string(),
            json!(if v_reason.is_empty() {
                "任务验收未通过"
            } else {
                v_reason
            }),
        );
    }

    let next_reason = next
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("任务未通过")
        .to_string();
    let mut off_map = current.as_object().cloned().unwrap_or_default();
    off_map.insert("health".to_string(), Value::Object(next));
    store.put("offering", Value::Object(off_map))?;

    reconcile_blocked_models(
        store,
        &c,
        &format!("task:{task_id}"),
        "task",
        v_at,
        &next_reason,
    )
}

pub fn clear_model_health(store: &mut Store, offering_id: &str) -> Result<(), Problem> {
    let o = store.require("offering", offering_id)?;
    if o.get("health").is_some_and(|h| !h.is_null()) {
        let v_conn = o
            .get("verification")
            .and_then(|v| v.get("connectionVersion"))
            .and_then(Value::as_i64)
            .unwrap_or(1);
        let v_at = o
            .get("verification")
            .and_then(|v| v.get("at"))
            .cloned()
            .unwrap_or(Value::Null);
        let mut map = o.as_object().cloned().unwrap_or_default();
        map.insert(
            "health".to_string(),
            json!({
                "connectionVersion": v_conn,
                "blocked": false,
                "taskFailures": 0,
                "hadSuccess": true,
                "lastTaskSuccessAt": v_at,
            }),
        );
        store.put("offering", Value::Object(map))?;
    }
    Ok(())
}

pub fn reconcile_call_health(store: &mut Store, channel_ids: &[String]) -> Result<bool, Problem> {
    let id_set: HashSet<&str> = channel_ids.iter().map(String::as_str).collect();
    let mut changed = false;
    let channels: Vec<Value> = store
        .list("channel")
        .into_iter()
        .filter(|c| {
            non_empty_str(c, "id").is_some_and(|id| id_set.contains(id)) && managed_health(store, c)
        })
        .collect();

    for c in channels {
        let cid = str_field(&c, "id").unwrap_or("").to_string();
        let conn_changed = non_empty_str(&c, "connectionChangedAt")
            .and_then(parse_iso_ms)
            .unwrap_or(0);
        let cred_changed = non_empty_str(&c, "credentialChangedAt")
            .and_then(parse_iso_ms)
            .unwrap_or(0);
        let since_ms = (Utc::now().timestamp_millis() - DAY_MS)
            .max(conn_changed)
            .max(cred_changed);
        let since = ms_to_iso(since_ms);

        let latest: Option<(String, String, Option<String>)> = store
            .db
            .query_row(
                "SELECT occurred_at,result,error_type FROM calls WHERE channel_id=? AND occurred_at>=? AND legacy_import=0 AND (origin IS NULL OR origin='live') ORDER BY occurred_at DESC,rowid DESC LIMIT 1",
                params![cid, since],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok();

        if let Some((occ_at, res, err_ty)) = &latest {
            if res == "success" {
                observe_channel_success(store, &cid, occ_at)?;
            }
            let err_s = err_ty.as_deref().unwrap_or("");
            let cur_c = store.require("channel", &cid)?;
            let ri_at = cur_c
                .get("runtimeIssue")
                .and_then(|ri| non_empty_str(ri, "at"));
            if res == "failure"
                && matches!(err_s, "rate" | "quota")
                && ri_at.is_none_or(|prev| prev < occ_at.as_str())
            {
                let account = non_empty_str(&cur_c, "accountId")
                    .and_then(|aid| store.get("account", aid));
                let auto_renew = account
                    .as_ref()
                    .and_then(|a| a.get("benefit"))
                    .and_then(|b| str_field(b, "renewal"))
                    == Some("automatic");
                let reason = if err_s == "rate" {
                    "限流，等待可用时段"
                } else if auto_renew {
                    "当日额度不足，等待自动刷新"
                } else {
                    "额度不足，等待余额或签到更新"
                };
                let mut map = cur_c.as_object().cloned().unwrap_or_default();
                map.insert(
                    "runtimeIssue".to_string(),
                    json!({
                        "type": err_s,
                        "at": occ_at,
                        "reason": reason,
                    }),
                );
                store.put("channel", Value::Object(map))?;
            } else if !matches!(err_s, "rate" | "quota")
                && ri_at.is_some_and(|prev| occ_at.as_str() >= prev)
            {
                let mut map = cur_c.as_object().cloned().unwrap_or_default();
                map.insert("runtimeIssue".to_string(), Value::Null);
                store.put("channel", Value::Object(map))?;
            }
        }

        let cur_c = store.require("channel", &cid)?;
        let c_conn = cur_c
            .get("connectionVersion")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        for model_id in string_vec(cur_c.get("models")) {
            let oid = format!("{cid}:{model_id}");
            let o = store.get("offering", &oid).unwrap_or_else(|| {
                json!({
                    "id": oid,
                    "channelId": cid,
                    "modelId": model_id,
                })
            });
            let rows: Vec<(String, String, Option<String>, Option<String>)> = {
                let mut stmt = store
                    .db
                    .prepare(
                        "SELECT occurred_at,result,error_type,summary FROM calls WHERE channel_id=? AND model=? AND occurred_at>=? AND legacy_import=0 AND (origin IS NULL OR origin='live') AND result IN ('success','failure') ORDER BY occurred_at DESC, rowid DESC LIMIT 20",
                    )
                    .map_err(Problem::internal)?;
                let iter = stmt
                    .query_map(params![cid, model_id, since], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<String>>(3)?,
                        ))
                    })
                    .map_err(Problem::internal)?;
                iter.flatten()
                    .filter(|(_, _, err_ty, summary)| {
                        let et = err_ty.as_deref().unwrap_or("");
                        !NON_QUALITY_ERRORS.contains(&et)
                            || summary.as_deref() == Some("账号封禁")
                    })
                    .collect()
            };
            if rows.is_empty() || rows[0].1 != "failure" {
                continue;
            }
            if let Some(last_succ) = o
                .get("health")
                .and_then(|h| non_empty_str(h, "lastTaskSuccessAt"))
            {
                if rows[0].0.as_str() <= last_succ {
                    continue;
                }
            }
            let streak = rows
                .iter()
                .position(|(_, res, _, _)| res == "success")
                .unwrap_or(rows.len());
            let key_err = (rows[0].2.as_deref() == Some("key")
                && !tags_of(&cur_c).iter().any(|t| t == "client_restricted"))
                || rows[0].3.as_deref() == Some("账号封禁");
            let retired = rows[0].3.as_deref() == Some("接口已停用");
            if !key_err && !retired && streak < 3 {
                continue;
            }
            let had_succ = o
                .get("health")
                .and_then(|h| h.get("hadSuccess"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || rows.iter().any(|(_, res, _, _)| res == "success");
            let mut h_map = o
                .get("health")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            h_map.insert("connectionVersion".to_string(), json!(c_conn));
            h_map.insert("blocked".to_string(), json!(true));
            h_map.insert(
                "failureType".to_string(),
                json!(if key_err { "invalid" } else { "call" }),
            );
            h_map.insert("callFailures".to_string(), json!(streak));
            h_map.insert("hadSuccess".to_string(), json!(had_succ));
            h_map.insert("at".to_string(), json!(rows[0].0));
            h_map.insert(
                "reason".to_string(),
                json!(if key_err {
                    "真实调用被上游拒绝鉴权".to_string()
                } else {
                    format!("连续 {streak} 次真实调用失败")
                }),
            );
            let mut o_map = o.as_object().cloned().unwrap_or_default();
            o_map.insert("health".to_string(), Value::Object(h_map));
            store.put("offering", Value::Object(o_map))?;
        }

        let health_at = store
            .list("offering")
            .into_iter()
            .filter(|o| str_field(o, "channelId") == Some(cid.as_str()))
            .filter_map(|o| {
                o.get("health")
                    .and_then(|h| non_empty_str(h, "at"))
                    .map(String::from)
            })
            .max()
            .unwrap_or_default();
        let cur_c = store.require("channel", &cid)?;
        if reconcile_blocked_models(
            store,
            &cur_c,
            &format!("calls:{cid}:{health_at}"),
            "calls",
            &health_at,
            "已排除限流、额度、输入和取消错误",
        )? {
            changed = true;
        }
    }
    Ok(changed)
}

// --- account-state.mjs ---

pub fn checkin_account(store: &Store, account: &Value) -> Result<Value, Problem> {
    if let Some(own) = account.get("sourceObservation") {
        let chk = own.get("checkin");
        if str_field(own, "source") == Some("all-api-hub")
            && own.get("enabled").and_then(Value::as_bool) != Some(false)
            && chk.and_then(|c| c.get("enabled")).and_then(Value::as_bool) == Some(true)
            && chk
                .and_then(|c| c.get("configured"))
                .and_then(Value::as_bool)
                == Some(true)
            && chk
                .and_then(|c| c.get("supported"))
                .and_then(Value::as_bool)
                == Some(true)
            && chk.and_then(|c| str_field(c, "availability")) == Some("enabled")
        {
            return Ok(account.clone());
        }
    }
    if let Some(exec_id) = non_empty_str(account, "checkinAccountId") {
        store.require("account", exec_id)
    } else {
        Ok(account.clone())
    }
}

pub fn automatic_checkin(store: &Store, account: &Value) -> bool {
    let Ok(executor) = checkin_account(store, account) else {
        return false;
    };
    let Some(obs) = executor.get("sourceObservation") else {
        return false;
    };
    let chk = obs.get("checkin");
    account.get("checkinEnabled").and_then(Value::as_bool) != Some(false)
        && executor
            .get("checkinArchive")
            .and_then(|ca| ca.get("active"))
            .and_then(Value::as_bool)
            != Some(true)
        && executor.get("checkinEnabled").and_then(Value::as_bool) != Some(false)
        && executor.get("enabled").and_then(Value::as_bool) != Some(false)
        && str_field(obs, "source") == Some("all-api-hub")
        && obs.get("present").and_then(Value::as_bool) != Some(false)
        && obs.get("enabled").and_then(Value::as_bool) != Some(false)
        && chk.and_then(|c| c.get("enabled")).and_then(Value::as_bool) == Some(true)
        && chk.and_then(|c| str_field(c, "supportStatus")) != Some("unsupported")
        && chk.and_then(|c| c.get("supported")).and_then(Value::as_bool) != Some(false)
}

pub fn link_checkin_accounts(store: &mut Store) -> Result<Vec<Value>, Problem> {
    static EXEC_ID_RE: OnceLock<Regex> = OnceLock::new();
    let sites: Vec<Value> = store
        .list("site")
        .into_iter()
        .filter(|s| {
            s.get("removed").and_then(Value::as_bool) != Some(true)
                && !is_truthy(s.get("mergedInto"))
        })
        .collect();
    let accounts: Vec<Value> = store
        .list("account")
        .into_iter()
        .filter(|a| !is_truthy(a.get("mergedInto")))
        .collect();
    let channels: Vec<Value> = store
        .list("channel")
        .into_iter()
        .filter(|c| {
            !is_removed(c)
                && !is_internal(c)
                && c.get("sourceOnly").and_then(Value::as_bool) != Some(true)
                && !is_truthy(c.get("mergedInto"))
        })
        .collect();

    let mut linked = Vec::new();
    let re = EXEC_ID_RE
        .get_or_init(|| Regex::new(r"^(personal-checkin|image-reward)-").unwrap());

    for executor in &accounts {
        let exec_id = str_field(executor, "id").unwrap_or("");
        let Some(obs) = executor.get("sourceObservation") else {
            continue;
        };
        let ext_id = str_field(obs, "externalId").unwrap_or("");
        let site_type = str_field(obs, "siteType").unwrap_or("");
        let eligible_exec = executor.get("enabled").and_then(Value::as_bool) != Some(false)
            && executor.get("checkinEnabled").and_then(Value::as_bool) != Some(false)
            && obs.get("enabled").and_then(Value::as_bool) != Some(false)
            && str_field(obs, "source") == Some("all-api-hub")
            && obs.get("present").and_then(Value::as_bool) != Some(false)
            && (re.is_match(ext_id) || matches!(site_type, "lupi" | "songbey" | "flowrealm"))
            && !channels
                .iter()
                .any(|c| str_field(c, "accountId") == Some(exec_id));
        if !eligible_exec {
            continue;
        }
        let exec_site_id = str_field(executor, "siteId").unwrap_or("");
        let Some(exec_site) = sites.iter().find(|s| str_field(s, "id") == Some(exec_site_id))
        else {
            continue;
        };
        let Some(host) = non_empty_str(exec_site, "url").and_then(url_hostname) else {
            continue;
        };

        let mut beneficiaries: Vec<String> = Vec::new();
        for s in &sites {
            let matches_host = [non_empty_str(s, "url"), non_empty_str(s, "checkinUrl")]
                .into_iter()
                .flatten()
                .any(|u| url_hostname(u).as_deref() == Some(host.as_str()));
            if !matches_host {
                continue;
            }
            let sid = str_field(s, "id").unwrap_or("");
            let mut acct_ids: Vec<String> = Vec::new();
            for c in &channels {
                if str_field(c, "siteId") == Some(sid) {
                    if let Some(aid) = non_empty_str(c, "accountId") {
                        if !acct_ids.iter().any(|x| x == aid) {
                            acct_ids.push(aid.to_string());
                        }
                    }
                }
            }
            if acct_ids.len() == 1 {
                beneficiaries.push(acct_ids.remove(0));
            }
        }
        if beneficiaries.len() != 1 {
            continue;
        }
        let ben_id = &beneficiaries[0];
        let account = store.require("account", ben_id)?;
        if let Some(existing_chk) = non_empty_str(&account, "checkinAccountId") {
            if existing_chk != exec_id {
                continue;
            }
        }
        if non_empty_str(&account, "checkinAccountId") != Some(exec_id) {
            let ver = account.get("version").and_then(Value::as_i64).unwrap_or(1);
            let mut ch = Map::new();
            ch.insert("checkinAccountId".to_string(), json!(exec_id));
            store.update("account", ben_id, ver, &ch)?;
            linked.push(json!({ "accountId": ben_id, "executorId": exec_id }));
        }
        let cur_exec = store.require("account", exec_id)?;
        if str_field(&cur_exec, "role") != Some("checkin") {
            let ver = cur_exec.get("version").and_then(Value::as_i64).unwrap_or(1);
            let mut ch = Map::new();
            ch.insert("role".to_string(), json!("checkin"));
            store.update("account", exec_id, ver, &ch)?;
        }
    }
    Ok(linked)
}

pub fn archive_depleted_accounts(
    store: &mut Store,
    account_ids: &[String],
) -> Result<Vec<String>, Problem> {
    let mut archived = Vec::new();
    let mut seen = HashSet::new();
    let now = Utc::now();

    for id in account_ids {
        if !seen.insert(id.clone()) {
            continue;
        }
        let account = store.require("account", id)?;
        let cur_bal = current_balance(Some(&account), now);
        let rights = entitlement(Some(&account), now);
        let pos_daily = rights
            .get("dailyBalance")
            .and_then(Value::as_f64)
            .is_some_and(|b| b > 0.0);
        let pos_long = rights
            .get("longBalance")
            .and_then(Value::as_f64)
            .is_some_and(|b| b > 0.0);
        let confirmed_at = str_field(&account, "confirmedAt").unwrap_or("").to_string();

        if cur_bal && (pos_daily || pos_long) {
            let cids: Vec<String> = store
                .list("channel")
                .into_iter()
                .filter(|c| str_field(c, "accountId") == Some(id.as_str()))
                .filter_map(|c| non_empty_str(&c, "id").map(String::from))
                .collect();
            for cid in cids {
                observe_success(store, "channel", &cid, "balance", &confirmed_at)?;
            }
        }

        if str_field(&account, "role") == Some("checkin")
            || !cur_bal
            || pos_daily
            || pos_long
            || automatic_checkin(store, &account)
            || account
                .get("benefit")
                .and_then(|b| str_field(b, "renewal"))
                == Some("automatic")
        {
            continue;
        }

        let target_channels: Vec<String> = store
            .list("channel")
            .into_iter()
            .filter(|c| {
                let mgmt = c.get("management");
                str_field(c, "accountId") == Some(id.as_str())
                    && c.get("enabled").and_then(Value::as_bool) == Some(true)
                    && c.get("sourceOnly").and_then(Value::as_bool) != Some(true)
                    && !is_truthy(c.get("mergedInto"))
                    && !is_removed(c)
                    && !is_internal(c)
                    && archive_of(c, None).is_empty()
                    && usage_of(c) != "rp"
                    && !tags_of(c).iter().any(|t| t == "no_probe")
                    && mgmt.and_then(|m| m.get("fixed")).and_then(Value::as_bool) != Some(true)
                    && mgmt
                        .and_then(|m| m.get("manualOnly"))
                        .and_then(Value::as_bool)
                        != Some(true)
                    && mgmt
                        .and_then(|m| m.get("prohibited"))
                        .and_then(Value::as_bool)
                        != Some(true)
                    && mgmt.and_then(|m| str_field(m, "state")) != Some("paused")
            })
            .filter_map(|c| non_empty_str(&c, "id").map(String::from))
            .collect();

        for cid in target_channels {
            let ev_id = format!("balance:{id}:{confirmed_at}");
            if archive_channel(
                store,
                &cid,
                "balance",
                &ev_id,
                "balance",
                &confirmed_at,
                "余额已耗尽，未启用自动签到",
            )? {
                archived.push(cid);
            }
        }
    }
    Ok(archived)
}

pub fn reconcile_checkin_balances(
    store: &mut Store,
    observed_account_ids: &[String],
) -> Result<Vec<String>, Problem> {
    let obs_set: HashSet<&str> = observed_account_ids.iter().map(String::as_str).collect();
    let mut changed = Vec::new();
    for account in store.list("account") {
        if is_truthy(account.get("mergedInto")) {
            continue;
        }
        let Some(chk_id) = non_empty_str(&account, "checkinAccountId") else {
            continue;
        };
        if !obs_set.contains(chk_id) {
            continue;
        }
        let Some(executor) = store.get("account", chk_id) else {
            continue;
        };
        if executor.get("balance").is_none_or(Value::is_null) {
            continue;
        }
        let unit = str_field(&executor, "unit").unwrap_or("");
        if !matches!(unit, "积分" | "点" | "白晶" | "张（当日）") {
            continue;
        }
        let Some(src_site) =
            non_empty_str(&executor, "siteId").and_then(|sid| store.get("site", sid))
        else {
            continue;
        };
        let Some(dst_site) =
            non_empty_str(&account, "siteId").and_then(|sid| store.get("site", sid))
        else {
            continue;
        };
        let src_host = non_empty_str(&src_site, "url").and_then(url_hostname);
        let dst_host = non_empty_str(&dst_site, "url").and_then(url_hostname);
        if src_host.is_none() || src_host != dst_host {
            continue;
        }
        let Some(exec_at) = non_empty_str(&executor, "confirmedAt").and_then(parse_iso_ms) else {
            continue;
        };
        if let Some(acct_at) = non_empty_str(&account, "confirmedAt").and_then(parse_iso_ms) {
            if acct_at >= exec_at {
                continue;
            }
        }
        let aid = str_field(&account, "id").unwrap_or("").to_string();
        let ver = account.get("version").and_then(Value::as_i64).unwrap_or(1);
        let mut ch = Map::new();
        ch.insert("balance".to_string(), executor.get("balance").cloned().unwrap_or(Value::Null));
        ch.insert("unit".to_string(), json!(unit));
        ch.insert(
            "confirmedAt".to_string(),
            executor.get("confirmedAt").cloned().unwrap_or(Value::Null),
        );
        if let Some(dbal) = executor.get("dailyBalance").filter(|v| !v.is_null()) {
            ch.insert("dailyBalance".to_string(), dbal.clone());
        }
        if let Some(lbal) = executor.get("longBalance").filter(|v| !v.is_null()) {
            ch.insert("longBalance".to_string(), lbal.clone());
        }
        ch.insert("balanceSourceAccountId".to_string(), json!(chk_id));
        store.update("account", &aid, ver, &ch)?;
        changed.push(aid);
    }
    Ok(changed)
}

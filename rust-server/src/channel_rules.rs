use crate::auth::AuthContext;
use crate::canonical::now_iso;
use crate::errors::Problem;
use crate::store::Store;
use rand::Rng;
use regex_lite::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::OnceLock;
use uuid::Uuid;

pub const TAG_KEYS: &[&str] = &[
    "client_restricted",
    "no_probe",
    "no_code",
    "no_nsfw",
    "code_only",
];

pub fn tag_label(key: &str) -> Option<&'static str> {
    match key {
        "client_restricted" => Some("客户端限定"),
        "no_probe" => Some("禁止测活"),
        "no_code" => Some("禁止代码"),
        "no_nsfw" => Some("禁止 NSFW"),
        "code_only" => Some("仅能用于代码"),
        _ => None,
    }
}

pub fn tag_labels_json() -> Value {
    json!({
        "client_restricted": "客户端限定",
        "no_probe": "禁止测活",
        "no_code": "禁止代码",
        "no_nsfw": "禁止 NSFW",
        "code_only": "仅能用于代码",
    })
}

pub const USAGE_ENTRIES: &[(&str, &str)] = &[
    ("general", "通用"),
    ("image", "生图"),
    ("video", "视频"),
    ("rp", "酒馆"),
];

pub fn usage_label(key: &str) -> &'static str {
    match key {
        "general" => "通用",
        "image" => "生图",
        "video" => "视频",
        "rp" => "酒馆",
        _ => "通用",
    }
}

pub fn usage_labels_json() -> Value {
    json!({
        "general": "通用",
        "image": "生图",
        "video": "视频",
        "rp": "酒馆",
    })
}

pub const ARCHIVE_ENTRIES: &[(&str, &str)] = &[
    ("website", "网站打不开"),
    ("balance", "无余额无签到"),
    ("invalid", "网站或 key 失效"),
    ("unstable", "调用不稳定"),
    ("call", "调用失败"),
    ("maintenance", "暂停维护"),
];

pub fn archive_label(key: &str) -> Option<&'static str> {
    match key {
        "website" => Some("网站打不开"),
        "balance" => Some("无余额无签到"),
        "invalid" => Some("网站或 key 失效"),
        "unstable" => Some("调用不稳定"),
        "call" => Some("调用失败"),
        "maintenance" => Some("暂停维护"),
        _ => None,
    }
}

pub fn archive_labels_json() -> Value {
    json!({
        "website": "网站打不开",
        "balance": "无余额无签到",
        "invalid": "网站或 key 失效",
        "unstable": "调用不稳定",
        "call": "调用失败",
        "maintenance": "暂停维护",
    })
}

pub fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

pub fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

pub fn non_empty_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    str_field(v, key).filter(|s| !s.is_empty())
}

pub fn string_vec(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

pub fn legacy_tags(c: &Value) -> Vec<String> {
    if str_field(c, "category") == Some("client") && is_truthy(c.get("client")) {
        vec!["client_restricted".to_string()]
    } else {
        Vec::new()
    }
}

pub fn tags_of(c: &Value) -> Vec<String> {
    match c.get("tags") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect(),
        _ => legacy_tags(c),
    }
}

pub fn channel_headers(store: &Store, c: &Value) -> Vec<Value> {
    let manual = str_field(c, "headersManagedBy") == Some("manual");
    let has_headers = c
        .get("headers")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if manual || has_headers {
        return c
            .get("headers")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
    }
    if let Some(hid) = non_empty_str(c, "credentialHeadersId") {
        if let Ok(Some(raw)) = store.reveal(hid) {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
                return map
                    .into_iter()
                    .map(|(name, value)| json!({ "name": name, "value": value }))
                    .collect();
            }
        }
    }
    Vec::new()
}

pub fn usage_of(c: &Value) -> &'static str {
    if let Some(u) = non_empty_str(c, "usage") {
        return match u {
            "image" => "image",
            "video" => "video",
            "rp" => "rp",
            _ => "general",
        };
    }
    if str_field(c, "category") == Some("rp")
        || is_truthy(c.get("nativeCredentialRef"))
        || is_truthy(c.get("tavern"))
    {
        return "rp";
    }
    if str_field(c, "category") == Some("media") {
        static VIDEO_RE: OnceLock<Regex> = OnceLock::new();
        let re = VIDEO_RE
            .get_or_init(|| Regex::new(r"(?i)hailuo|veo|sora|kling|vidu|video").unwrap());
        let has_video = string_vec(c.get("models")).iter().any(|m| re.is_match(m));
        return if has_video { "video" } else { "image" };
    }
    "general"
}

pub fn is_removed(c: &Value) -> bool {
    str_field(c, "availability") == Some("已移除")
        || c.get("management")
            .and_then(|m| str_field(m, "state"))
            == Some("removed")
}

pub fn is_internal(c: &Value) -> bool {
    c.get("internal").and_then(Value::as_bool) == Some(true)
}

pub fn is_rp(c: &Value) -> bool {
    usage_of(c) == "rp"
}

pub fn archive_of(c: &Value, site: Option<&Value>) -> Vec<String> {
    if is_removed(c) {
        return Vec::new();
    }
    if let Some(obj) = c.as_object() {
        if obj.contains_key("archiveReason") {
            return match non_empty_str(c, "archiveReason") {
                Some(r) => vec![r.to_string()],
                None => Vec::new(),
            };
        }
    }

    static WEB_RE: OnceLock<Regex> = OnceLock::new();
    static BAL_RE: OnceLock<Regex> = OnceLock::new();
    static INV_RE: OnceLock<Regex> = OnceLock::new();
    static CALL_RE: OnceLock<Regex> = OnceLock::new();
    static RATE_QUOTA_RE: OnceLock<Regex> = OnceLock::new();
    static MAINT_RE: OnceLock<Regex> = OnceLock::new();

    let mut parts = Vec::new();
    if let Some(av) = non_empty_str(c, "availability") {
        parts.push(av);
    }
    if let Some(ci) = c.get("callIssue") {
        if let Some(s) = ci.as_str() {
            if !s.is_empty() {
                parts.push(s);
            }
        } else if let Some(s) = non_empty_str(ci, "reason") {
            parts.push(s);
        }
    }
    let reason = parts.join(" ");
    let mgmt_state = c.get("management").and_then(|m| str_field(m, "state"));

    let mut issues: Vec<String> = Vec::new();
    fn push_issue(issues: &mut Vec<String>, k: &str) {
        if !issues.iter().any(|x| x == k) {
            issues.push(k.to_string());
        }
    }

    let site_down = site.is_some_and(|s| {
        !is_truthy(s.get("websiteObservation"))
            && s.get("siteDown").and_then(Value::as_bool) == Some(true)
    });
    if site_down
        || (mgmt_state == Some("closed") && non_empty_str(c, "availability").is_none())
        || WEB_RE
            .get_or_init(|| Regex::new(r"网站打不开|网站关闭|关站").unwrap())
            .is_match(&reason)
    {
        push_issue(&mut issues, "website");
    }
    if BAL_RE
        .get_or_init(|| Regex::new(r"无余额|余额耗尽|没钱|无签到").unwrap())
        .is_match(&reason)
    {
        push_issue(&mut issues, "balance");
    }
    if INV_RE
        .get_or_init(|| {
            Regex::new(r"网站或key失效|网站或 key 失效|key.*(失效|缺失|丢失)|已封|封禁|未注册")
                .unwrap()
        })
        .is_match(&reason)
    {
        push_issue(&mut issues, "invalid");
    }
    if reason.contains("不稳定") {
        push_issue(&mut issues, "unstable");
    }
    if CALL_RE
        .get_or_init(|| Regex::new(r"调用失败|调不通|模型.*失败").unwrap())
        .is_match(&reason)
    {
        push_issue(&mut issues, "call");
    }
    if is_truthy(c.get("callIssue"))
        && issues.is_empty()
        && !RATE_QUOTA_RE
            .get_or_init(|| Regex::new(r"(?i)429|限流|rate.limit|余额|quota").unwrap())
            .is_match(&reason)
    {
        push_issue(&mut issues, "call");
    }
    if MAINT_RE
        .get_or_init(|| Regex::new(r"维护|模型不足|没模型").unwrap())
        .is_match(&reason)
        || (mgmt_state == Some("maintenance") && issues.is_empty())
    {
        push_issue(&mut issues, "maintenance");
    }
    issues
}

pub fn gateway_block(c: &Value) -> Option<&'static str> {
    if str_field(c, "accessMode") == Some("web") {
        return Some("网页账号，调用 API 尚未接入");
    }
    if usage_of(c) == "rp" {
        return Some("酒馆分组只在酒馆维护，不导入 New API");
    }
    if c.get("gatewayAllowed").and_then(Value::as_bool) == Some(false) {
        return Some("此渠道不允许导入 New API");
    }
    None
}

pub fn capabilities_of(c: &Value) -> Vec<String> {
    if let Some(Value::Array(arr)) = c.get("capabilities") {
        return arr
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
    }
    if str_field(c, "category") == Some("media") {
        static IMG_RE: OnceLock<Regex> = OnceLock::new();
        static VID_RE: OnceLock<Regex> = OnceLock::new();
        let img_re = IMG_RE
            .get_or_init(|| Regex::new(r"(?i)image|dall-e|flux|imagen|stable-diffusion").unwrap());
        let vid_re = VID_RE
            .get_or_init(|| Regex::new(r"(?i)hailuo|veo|sora|kling|vidu|video").unwrap());
        let models = string_vec(c.get("models"));
        let mut out = Vec::new();
        if is_truthy(c.get("imageAudit")) || models.iter().any(|m| img_re.is_match(m)) {
            out.push("image".to_string());
        }
        if is_truthy(c.get("videoAudit")) || models.iter().any(|m| vid_re.is_match(m)) {
            out.push("video".to_string());
        }
        out
    } else {
        vec!["text".to_string()]
    }
}

pub fn applications_of(c: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_uniq = |s: &str| {
        if !s.is_empty() && !out.iter().any(|x| x == s) {
            out.push(s.to_string());
        }
    };
    if let Some(Value::Array(bindings)) = c.get("bindings") {
        for b in bindings {
            if let Some(s) = b.as_str() {
                push_uniq(s);
            } else if let Some(s) = str_field(b, "application") {
                push_uniq(s);
            }
        }
    }
    if let Some(gw) = c.get("gateway") {
        if !gw.is_null() && str_field(gw, "sourceId") != Some("cpa") {
            push_uniq("New API");
        }
    }
    if usage_of(c) == "rp" {
        push_uniq("酒馆");
    }
    out
}

pub fn rp_channels(store: &Store, auth: &AuthContext) -> Result<Vec<Value>, Problem> {
    if auth.role != "admin" && auth.role != "rp" {
        return Err(Problem::new(403, "RP 连接未授权"));
    }
    let allowed_ids: HashSet<String> = auth.scope_channel_ids().into_iter().collect();
    Ok(store
        .list("channel")
        .into_iter()
        .filter(|c| {
            is_rp(c)
                && (auth.role == "admin"
                    || str_field(c, "id").is_some_and(|id| allowed_ids.contains(id)))
        })
        .collect())
}

pub fn validate_tags(tags: &[String]) -> Result<Vec<String>, Problem> {
    for tag in tags {
        if !TAG_KEYS.contains(&tag.as_str()) {
            return Err(Problem::new(400, "存在不支持的渠道标签"));
        }
    }
    if tags.iter().any(|t| t == "no_code") && tags.iter().any(|t| t == "code_only") {
        return Err(Problem::new(400, "禁止代码和仅能用于代码不能同时设置"));
    }
    let mut out = Vec::new();
    for tag in tags {
        if !out.contains(tag) {
            out.push(tag.clone());
        }
    }
    Ok(out)
}

pub fn probe_block(store: &Store, c: &Value, channels: Option<&[Value]>) -> Option<&'static str> {
    if str_field(c, "accessMode") == Some("web") {
        return Some("网页资源尚无调用 API");
    }
    if is_truthy(c.get("mergedInto")) || c.get("sourceOnly").and_then(Value::as_bool) == Some(true)
    {
        return Some("已合并或仅来源资料");
    }
    if is_removed(c)
        || c.get("management")
            .and_then(|m| m.get("prohibited"))
            .and_then(Value::as_bool)
            == Some(true)
    {
        return Some("已移除或禁止使用");
    }
    if is_internal(c) {
        return Some("内部订阅转发，本版不接入");
    }
    if c.get("management").and_then(|m| str_field(m, "state")) == Some("paused") {
        return Some("人工暂停");
    }
    if tags_of(c).iter().any(|t| t == "no_probe") {
        return Some("禁止测活");
    }
    if let Some(cid) = non_empty_str(c, "credentialId") {
        let same_ids = store.same_fingerprint_ids(cid);
        let owned_list;
        let all_channels: &[Value] = match channels {
            Some(slice) => slice,
            None => {
                owned_list = store.list("channel");
                &owned_list
            }
        };
        let peer_blocked = all_channels.iter().any(|other| {
            non_empty_str(other, "credentialId").is_some_and(|ocid| same_ids.contains(ocid))
                && tags_of(other).iter().any(|t| t == "no_probe")
        });
        if peer_blocked {
            return Some("同一凭据的关联渠道禁止测活");
        }
    }
    None
}

pub fn task_block(c: &Value, task: &Value) -> Option<&'static str> {
    let tags = tags_of(c);
    let purpose = str_field(task, "purpose");
    if tags.iter().any(|t| t == "no_code") && purpose == Some("code") {
        return Some("渠道禁止代码任务");
    }
    if tags.iter().any(|t| t == "code_only") && purpose != Some("code") {
        return Some("该渠道仅能用于代码，请使用明确的代码任务");
    }
    if tags.iter().any(|t| t == "no_nsfw") && task.get("nsfw").and_then(Value::as_bool) == Some(true)
    {
        return Some("渠道禁止 NSFW");
    }
    if tags.iter().any(|t| t == "client_restricted")
        && c.get("nativePassthrough").and_then(Value::as_bool) != Some(true)
    {
        let req_client = c
            .get("clientRequirements")
            .and_then(|cr| non_empty_str(cr, "client"))
            .or_else(|| non_empty_str(c, "client"));
        let task_client = non_empty_str(task, "client");
        if req_client.is_none() || task_client != req_client {
            return Some("请使用渠道限定的客户端或已验证的 New API 透传");
        }
    }
    None
}

// --- newapi-channel.mjs ---

pub fn new_api_type(protocol: Option<&str>) -> i64 {
    match protocol {
        Some("Anthropic") => 14,
        Some("Gemini") => 24,
        _ => 1,
    }
}

fn type_protocol(ty: Option<&Value>) -> &'static str {
    match ty.and_then(Value::as_i64) {
        Some(14) => "Anthropic",
        Some(24) => "Gemini",
        _ => "OpenAI",
    }
}

pub fn channel_type(protocol: Option<&str>, remote: Option<&Value>) -> i64 {
    if let Some(rem) = remote {
        if !rem.is_null() {
            if let Some(rem_ty) = rem.get("type").and_then(Value::as_i64) {
                let normalized_proto = match protocol {
                    Some("OpenAI Responses") => Some("OpenAI"),
                    other => other,
                };
                if Some(type_protocol(rem.get("type"))) == normalized_proto {
                    return rem_ty;
                }
            }
        }
    }
    new_api_type(protocol)
}

pub fn header_override(headers: &[Value]) -> String {
    let mut map = Map::new();
    for h in headers {
        if let (Some(name), Some(val)) = (h.get("name").and_then(Value::as_str), h.get("value")) {
            map.insert(name.to_string(), val.clone());
        }
    }
    serde_json::to_string(&Value::Object(map)).unwrap_or_else(|_| "{}".to_string())
}

pub fn passthrough_setting(c: &Value) -> Option<String> {
    if c.get("nativePassthrough").and_then(Value::as_bool) == Some(true) {
        Some(r#"{"pass_through_body_enabled":true}"#.to_string())
    } else {
        None
    }
}

// --- verification-task.mjs ---

pub fn smoke_supported(c: &Value) -> bool {
    !tags_of(c).iter().any(|t| t == "client_restricted") && str_field(c, "protocol") == Some("OpenAI")
}

pub struct VerificationTask {
    pub id: &'static str,
    pub purpose: &'static str,
    pub prompt: String,
    a: i64,
    b: i64,
    code: bool,
}

impl VerificationTask {
    pub fn generate(c: &Value) -> Self {
        let mut rng = rand::thread_rng();
        let a = rng.gen_range(4..20);
        let b = rng.gen_range(21..40);
        let code = !string_vec(c.get("tags")).iter().any(|t| t == "no_code");
        let prompt = if code {
            format!(
                "检查这段 JavaScript：const values = [{b}, {a}, {b}]; const unique = values.sort((a,b)=>a-b);。它本想得到升序去重数组。只返回 JSON：original 为实际 unique 数组，fixed 为正确去重结果，bug 为一句话解释错误。不写 Markdown。"
            )
        } else {
            format!(
                "库存有 {a} 箱，每箱 3 件；又收到 {b} 件，随后发出 {a} 件。只返回 JSON：received 为收货前件数，remaining 为最后件数，explanation 为一句话计算依据。不写 Markdown。"
            )
        };
        Self {
            id: if code {
                "array-review-v1"
            } else {
                "inventory-reasoning-v1"
            },
            purpose: if code { "code" } else { "chat" },
            prompt,
            a,
            b,
            code,
        }
    }

    pub fn as_task_json(&self) -> Value {
        json!({
            "id": self.id,
            "purpose": self.purpose,
        })
    }

    pub fn accept(&self, content: &str) -> bool {
        let trimmed = content.trim();
        let cleaned = trimmed
            .strip_prefix("```json")
            .or_else(|| trimmed.strip_prefix("```"))
            .unwrap_or(trimmed)
            .trim();
        let cleaned = cleaned.strip_suffix("```").unwrap_or(cleaned).trim();
        let Ok(data) = serde_json::from_str::<Value>(cleaned) else {
            return false;
        };
        if self.code {
            data.get("original") == Some(&json!([self.a, self.b, self.b]))
                && data.get("fixed") == Some(&json!([self.a, self.b]))
                && non_empty_str(&data, "bug").is_some()
        } else {
            data.get("received").and_then(Value::as_i64) == Some(self.a * 3)
                && data.get("remaining").and_then(Value::as_i64) == Some(self.a * 2 + self.b)
                && non_empty_str(&data, "explanation").is_some()
        }
    }
}

// --- hub-keys.mjs ---

pub fn hub_key_id(key: &Value) -> String {
    format!(
        "{}:{}",
        str_field(key, "source").unwrap_or(""),
        str_field(key, "externalId").unwrap_or("")
    )
}

pub fn save_hub_key(store: &mut Store, account_id: &str, mut key: Value) -> Result<(), Problem> {
    let account = store.require("account", account_id)?;
    let existing = account
        .get("hubKeys")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let status = if non_empty_str(&key, "credentialId").is_some() {
        "present"
    } else {
        "missing"
    };
    if let Some(m) = key.as_object_mut() {
        m.insert("credentialStatus".to_string(), Value::String(status.to_string()));
    }
    let target_id = hub_key_id(&key);
    let mut next_keys: Vec<Value> = existing
        .into_iter()
        .filter(|x| hub_key_id(x) != target_id)
        .collect();
    next_keys.push(key);
    let mut acct_map = account.as_object().cloned().unwrap_or_default();
    acct_map.insert("hubKeys".to_string(), Value::Array(next_keys));
    store.put("account", Value::Object(acct_map))?;
    Ok(())
}

pub fn seed_hub_keys(store: &mut Store) -> Result<(), Problem> {
    for c in store.list("channel") {
        let Some(obs) = c.get("hubObservation").filter(|v| v.is_object()) else {
            continue;
        };
        let Some(account_id) = non_empty_str(&c, "accountId") else {
            continue;
        };
        let mut key_map = obs.as_object().cloned().unwrap_or_default();
        key_map.insert("id".to_string(), Value::String(Uuid::new_v4().to_string()));
        if let Some(cid) = c.get("id") {
            key_map.insert("channelId".to_string(), cid.clone());
        }
        if let Some(cred) = c.get("credentialId") {
            key_map.insert("credentialId".to_string(), cred.clone());
        }
        if let Some(hcred) = c.get("credentialHeadersId") {
            key_map.insert("credentialHeadersId".to_string(), hcred.clone());
        }
        save_hub_key(store, account_id, Value::Object(key_map))?;
    }
    store.set_setting(
        "migration:hub-account-keys-v1",
        &json!({ "at": now_iso() }),
    )?;
    Ok(())
}

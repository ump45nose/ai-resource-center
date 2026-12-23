use chrono::{DateTime, Datelike, Duration, SecondsFormat, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use regex_lite::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::OnceLock;
use url::Url;

pub fn normalize_url(value: &str) -> Result<String, String> {
    let mut u = Url::parse(value).map_err(|_| "Invalid URL".to_string())?;
    u.set_fragment(None);
    u.set_query(None);
    let trimmed_path = u.path().trim_end_matches('/').to_string();
    u.set_path(&trimmed_path);
    Ok(u.as_str().trim_end_matches('/').to_string())
}

pub fn canonical_api(value: &str, protocol: &str) -> Result<String, String> {
    let norm = normalize_url(value)?;
    let mut u = Url::parse(&norm).map_err(|_| "Invalid URL".to_string())?;
    let proto = if protocol.is_empty() { "OpenAI" } else { protocol };
    if matches!(proto, "OpenAI" | "OpenAI Responses" | "Anthropic") {
        let p = u.path().to_string();
        if let Some(stripped) = p.strip_suffix("/v1") {
            u.set_path(stripped);
        }
    }
    Ok(u.as_str().trim_end_matches('/').to_string())
}

pub fn url_origin(value: &str) -> Option<String> {
    let u = Url::parse(value).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    let host = u.host_str()?;
    match u.port() {
        Some(port) => Some(format!("{}://{}:{}", u.scheme(), host, port)),
        None => Some(format!("{}://{}", u.scheme(), host)),
    }
}

pub fn url_host_with_port(value: &str) -> Option<String> {
    let u = Url::parse(value).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    let host = u.host_str()?;
    match u.port() {
        Some(port) => Some(format!("{host}:{port}")),
        None => Some(host.to_string()),
    }
}

pub fn url_hostname(value: &str) -> Option<String> {
    let u = Url::parse(value).ok()?;
    u.host_str().map(|s| s.to_string())
}

pub fn normalize_headers(input: &[Value]) -> Result<Vec<Value>, String> {
    static TOKEN_RE: OnceLock<Regex> = OnceLock::new();
    let re = TOKEN_RE.get_or_init(|| Regex::new(r"^[!#$%&'*+.^_`|~0-9a-z-]+$").unwrap());
    let protected: HashSet<&str> = [
        "authorization",
        "x-api-key",
        "api-key",
        "host",
        "content-length",
        "connection",
        "transfer-encoding",
        "cookie",
        "proxy-authorization",
    ]
    .into_iter()
    .collect();

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in input {
        let raw_name = item.get("name").and_then(Value::as_str).unwrap_or("");
        let val = item.get("value").and_then(Value::as_str).unwrap_or("");
        let name = raw_name.trim().to_ascii_lowercase();
        if name.is_empty() && val.is_empty() {
            continue;
        }
        if !re.is_match(&name) || val.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
            return Err("请求头名称或值不合法".to_string());
        }
        if protected.contains(name.as_str()) {
            return Err(format!("{name} 由凭据或传输机制管理"));
        }
        if !seen.insert(name.clone()) {
            return Err(format!("请求头 {name} 重复"));
        }
        out.push(json!({ "name": name, "value": val }));
    }
    Ok(out)
}

pub fn parse_tz(tz_name: &str) -> Result<Tz, String> {
    if tz_name.eq_ignore_ascii_case("UTC") {
        return Ok(chrono_tz::UTC);
    }
    tz_name
        .parse::<Tz>()
        .map_err(|_| format!("不支持的时区：{tz_name}"))
}

pub fn day_key(time: DateTime<Utc>, tz_name: &str) -> String {
    let tz = parse_tz(tz_name).unwrap_or(chrono_tz::Asia::Shanghai);
    let local = time.with_timezone(&tz);
    format!("{:04}-{:02}-{:02}", local.year(), local.month(), local.day())
}

pub fn day_key_iso(iso: &str, tz_name: &str) -> String {
    let dt = DateTime::parse_from_rfc3339(iso)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());
    day_key(dt, tz_name)
}

pub fn clock_hm(time: DateTime<Utc>, tz_name: &str) -> String {
    let tz = parse_tz(tz_name).unwrap_or(chrono_tz::Asia::Shanghai);
    let local = time.with_timezone(&tz);
    format!("{:02}:{:02}", local.hour(), local.minute())
}

pub fn next_reset(time_iso: &str, tz_name: &str, reset_at: &str) -> Result<String, String> {
    let now = DateTime::parse_from_rfc3339(time_iso)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|_| "时间格式无效".to_string())?;
    let tz = parse_tz(tz_name)?;
    let mut parts = reset_at.split(':');
    let hour: u32 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "重置时间格式无效".to_string())?;
    let minute: u32 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "重置时间格式无效".to_string())?;

    let local_now = now.with_timezone(&tz);
    let mut target_date = local_now.date_naive();
    if hour * 60 + minute <= local_now.hour() * 60 + local_now.minute() {
        target_date = target_date
            .succ_opt()
            .ok_or_else(|| "日期溢出".to_string())?;
    }
    let naive_target = target_date
        .and_hms_opt(hour, minute, 0)
        .ok_or_else(|| "重置时间不合法".to_string())?;
    let resolved = match tz.from_local_datetime(&naive_target) {
        chrono::LocalResult::Single(dt) => dt,
        chrono::LocalResult::Ambiguous(dt1, _) => dt1,
        chrono::LocalResult::None => {
            return Err("该重置时刻在所选时区不存在，请填写明确截止时间".to_string())
        }
    };
    if resolved.hour() != hour || resolved.minute() != minute || resolved.date_naive() != target_date
    {
        return Err("该重置时刻在所选时区不存在，请填写明确截止时间".to_string());
    }
    Ok(resolved
        .with_timezone(&Utc)
        .to_rfc3339_opts(SecondsFormat::Millis, true))
}

pub fn window_open(windows: Option<&[Value]>, tz_name: &str, now: DateTime<Utc>) -> bool {
    let Some(list) = windows else {
        return true;
    };
    if list.is_empty() {
        return true;
    }
    let t = clock_hm(now, tz_name);
    list.iter().any(|w| {
        let start = w.get("start").and_then(Value::as_str).unwrap_or("");
        let end = w.get("end").and_then(Value::as_str).unwrap_or("");
        if start <= end {
            t.as_str() >= start && t.as_str() < end
        } else {
            t.as_str() >= start || t.as_str() < end
        }
    })
}

pub fn error_type(text: &str, status: u16) -> &'static str {
    static RATE_RE: OnceLock<Regex> = OnceLock::new();
    static QUOTA_RE: OnceLock<Regex> = OnceLock::new();
    static KEY_RE: OnceLock<Regex> = OnceLock::new();
    static ACCOUNT_RE: OnceLock<Regex> = OnceLock::new();
    static INPUT_RE: OnceLock<Regex> = OnceLock::new();
    static CANCEL_RE: OnceLock<Regex> = OnceLock::new();

    if status == 429
        || RATE_RE
            .get_or_init(|| Regex::new(r"(?i)rate.?limit|限流").unwrap())
            .is_match(text)
    {
        return "rate";
    }
    if QUOTA_RE
        .get_or_init(|| Regex::new(r"(?i)quota|balance|余额|insufficient|额度").unwrap())
        .is_match(text)
    {
        return "quota";
    }
    if status == 401
        || KEY_RE
            .get_or_init(|| Regex::new(r"(?i)invalid.*key|invalid.*token|key.*无效").unwrap())
            .is_match(text)
    {
        return "key";
    }
    if status == 403
        || ACCOUNT_RE
            .get_or_init(|| Regex::new(r"(?i)verification|账号验证").unwrap())
            .is_match(text)
    {
        return "account";
    }
    if status == 400
        || INPUT_RE
            .get_or_init(|| Regex::new(r"(?i)context.*length|invalid.*request").unwrap())
            .is_match(text)
    {
        return "input";
    }
    if CANCEL_RE
        .get_or_init(|| Regex::new(r"(?i)cancel").unwrap())
        .is_match(text)
    {
        return "cancelled";
    }
    "upstream"
}

pub fn error_label(err_type: &str) -> &'static str {
    match err_type {
        "rate" => "限流",
        "quota" => "余额或额度不足",
        "key" => "调用凭据错误",
        "account" => "账号需验证",
        "input" => "请求或模型不兼容",
        "cancelled" => "请求取消",
        "upstream" => "上游调用失败",
        _ => "原因未确认",
    }
}

pub fn valid_business_date(day: &str) -> bool {
    if day.len() != 10 {
        return false;
    }
    let bytes = day.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .map(|d| d.format("%Y-%m-%d").to_string() == day)
        .unwrap_or(false)
}

pub fn days_ago_iso(days: i64) -> String {
    (Utc::now() - Duration::days(days)).to_rfc3339_opts(SecondsFormat::Millis, true)
}

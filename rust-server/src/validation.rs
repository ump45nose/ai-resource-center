use crate::channel_rules::{ARCHIVE_ENTRIES, TAG_KEYS, USAGE_ENTRIES};
use crate::domain::parse_tz;
use crate::errors::Problem;
use regex_lite::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

#[derive(Clone)]
pub enum VSchema {
    Any,
    Bool,
    Str {
        min: Option<usize>,
        max: Option<usize>,
        trim: bool,
        kind: StrKind,
    },
    Enum(Vec<&'static str>),
    Int {
        min: Option<i64>,
        max: Option<i64>,
        coerce: bool,
    },
    Num {
        min: Option<f64>,
        max: Option<f64>,
    },
    StrOrNum,
    Array {
        item: Box<VSchema>,
        min: Option<usize>,
        max: Option<usize>,
    },
    Record(Box<VSchema>),
    Object {
        fields: Vec<FieldSpec>,
        strict: bool,
    },
    Nullable(Box<VSchema>),
}

#[derive(Clone, Copy)]
pub enum StrKind {
    Plain,
    Url,
    HttpUrl,
    IsoDateTime,
    DateYmd,
    ClockHm,
    Timezone,
    Hex64,
}

#[derive(Clone)]
pub struct FieldSpec {
    pub name: &'static str,
    pub schema: VSchema,
    pub optional: bool,
    pub default: Option<Value>,
}

impl FieldSpec {
    pub fn req(name: &'static str, schema: VSchema) -> Self {
        Self {
            name,
            schema,
            optional: false,
            default: None,
        }
    }

    pub fn opt(name: &'static str, schema: VSchema) -> Self {
        Self {
            name,
            schema,
            optional: true,
            default: None,
        }
    }

    pub fn def(name: &'static str, schema: VSchema, default: Value) -> Self {
        Self {
            name,
            schema,
            optional: true,
            default: Some(default),
        }
    }
}

impl VSchema {
    pub fn nullable(self) -> Self {
        Self::Nullable(Box::new(self))
    }

    pub fn patch_object(&self) -> Self {
        match self {
            Self::Object { fields, strict } => Self::Object {
                fields: fields
                    .iter()
                    .map(|f| FieldSpec {
                        name: f.name,
                        schema: f.schema.clone(),
                        optional: true,
                        default: None,
                    })
                    .collect(),
                strict: *strict,
            },
            other => other.clone(),
        }
    }

    pub fn parse(&self, val: &Value) -> Result<Value, Problem> {
        let mut issues = Vec::new();
        let out = self.validate_inner(val, "", &mut issues);
        if !issues.is_empty() {
            return Err(Problem::validation(&issues));
        }
        Ok(out)
    }

    fn validate_inner(
        &self,
        val: &Value,
        path: &str,
        issues: &mut Vec<(String, String)>,
    ) -> Value {
        let join_path = |sub: &str| -> String {
            if path.is_empty() {
                sub.to_string()
            } else {
                format!("{path}.{sub}")
            }
        };

        match self {
            Self::Any => val.clone(),
            Self::Nullable(inner) => {
                if val.is_null() {
                    Value::Null
                } else {
                    inner.validate_inner(val, path, issues)
                }
            }
            Self::Bool => match val.as_bool() {
                Some(b) => Value::Bool(b),
                None => {
                    issues.push((path.to_string(), "需要布尔值".to_string()));
                    Value::Null
                }
            },
            Self::Str {
                min,
                max,
                trim,
                kind,
            } => {
                let Some(raw_s) = val.as_str() else {
                    issues.push((path.to_string(), "需要字符串".to_string()));
                    return Value::Null;
                };
                let s = if *trim { raw_s.trim() } else { raw_s };
                let char_len = s.chars().count();
                if let Some(mn) = min {
                    if char_len < *mn {
                        issues.push((path.to_string(), format!("长度不能少于 {mn}")));
                    }
                }
                if let Some(mx) = max {
                    if char_len > *mx {
                        issues.push((path.to_string(), format!("长度不能超过 {mx}")));
                    }
                }
                match kind {
                    StrKind::Plain => {}
                    StrKind::Url => {
                        if url::Url::parse(s).is_err() {
                            issues.push((path.to_string(), "URL 格式不正确".to_string()));
                        }
                    }
                    StrKind::HttpUrl => match url::Url::parse(s) {
                        Ok(u) if matches!(u.scheme(), "http" | "https") => {}
                        _ => {
                            issues.push((path.to_string(), "需要 HTTP(S) 地址".to_string()));
                        }
                    },
                    StrKind::IsoDateTime => {
                        if chrono::DateTime::parse_from_rfc3339(s).is_err() {
                            issues.push((path.to_string(), "需要 ISO 时间格式".to_string()));
                        }
                    }
                    StrKind::DateYmd => {
                        static YMD_RE: OnceLock<Regex> = OnceLock::new();
                        let re = YMD_RE.get_or_init(|| Regex::new(r"^\d{4}-\d{2}-\d{2}$").unwrap());
                        if !re.is_match(s) {
                            issues.push((path.to_string(), "需要 YYYY-MM-DD 日期".to_string()));
                        }
                    }
                    StrKind::ClockHm => {
                        static HM_RE: OnceLock<Regex> = OnceLock::new();
                        let re = HM_RE
                            .get_or_init(|| Regex::new(r"^([01]\d|2[0-3]):[0-5]\d$").unwrap());
                        if !re.is_match(s) {
                            issues.push((path.to_string(), "需要 HH:MM 时间".to_string()));
                        }
                    }
                    StrKind::Timezone => {
                        if parse_tz(s).is_err() {
                            issues.push((path.to_string(), "时区不受支持".to_string()));
                        }
                    }
                    StrKind::Hex64 => {
                        if s.len() != 64
                            || !s
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                        {
                            issues.push((path.to_string(), "需要 64 位十六进制摘要".to_string()));
                        }
                    }
                }
                Value::String(s.to_string())
            }
            Self::Enum(allowed) => match val.as_str() {
                Some(s) if allowed.contains(&s) => Value::String(s.to_string()),
                _ => {
                    issues.push((path.to_string(), "取值不在允许范围内".to_string()));
                    Value::Null
                }
            },
            Self::Int { min, max, coerce } => {
                let parsed: Option<i64> = if let Some(i) = val.as_i64() {
                    Some(i)
                } else if let Some(f) = val.as_f64() {
                    if f.is_finite() && f.fract() == 0.0 {
                        Some(f as i64)
                    } else {
                        None
                    }
                } else if *coerce {
                    val.as_str().and_then(|s| s.trim().parse::<i64>().ok())
                } else {
                    None
                };
                let Some(n) = parsed else {
                    issues.push((path.to_string(), "需要整数".to_string()));
                    return Value::Null;
                };
                if let Some(mn) = min {
                    if n < *mn {
                        issues.push((path.to_string(), format!("不能小于 {mn}")));
                    }
                }
                if let Some(mx) = max {
                    if n > *mx {
                        issues.push((path.to_string(), format!("不能大于 {mx}")));
                    }
                }
                json!(n)
            }
            Self::Num { min, max } => {
                let Some(n) = val.as_f64().filter(|f| f.is_finite()) else {
                    issues.push((path.to_string(), "需要数字".to_string()));
                    return Value::Null;
                };
                if let Some(mn) = min {
                    if n < *mn {
                        issues.push((path.to_string(), format!("不能小于 {mn}")));
                    }
                }
                if let Some(mx) = max {
                    if n > *mx {
                        issues.push((path.to_string(), format!("不能大于 {mx}")));
                    }
                }
                val.clone()
            }
            Self::StrOrNum => {
                if val.is_string() || val.as_f64().is_some_and(f64::is_finite) {
                    val.clone()
                } else {
                    issues.push((path.to_string(), "需要字符串或数字".to_string()));
                    Value::Null
                }
            }
            Self::Array { item, min, max } => {
                let Some(arr) = val.as_array() else {
                    issues.push((path.to_string(), "需要数组".to_string()));
                    return Value::Null;
                };
                if let Some(mn) = min {
                    if arr.len() < *mn {
                        issues.push((path.to_string(), format!("至少需要 {mn} 项")));
                    }
                }
                if let Some(mx) = max {
                    if arr.len() > *mx {
                        issues.push((path.to_string(), format!("最多允许 {mx} 项")));
                    }
                }
                let mut out = Vec::with_capacity(arr.len());
                for (idx, elem) in arr.iter().enumerate() {
                    let sub_p = join_path(&idx.to_string());
                    out.push(item.validate_inner(elem, &sub_p, issues));
                }
                Value::Array(out)
            }
            Self::Record(val_schema) => {
                let Some(map) = val.as_object() else {
                    issues.push((path.to_string(), "需要对象".to_string()));
                    return Value::Null;
                };
                let mut out = Map::with_capacity(map.len());
                for (k, v) in map {
                    let sub_p = join_path(k);
                    out.insert(k.clone(), val_schema.validate_inner(v, &sub_p, issues));
                }
                Value::Object(out)
            }
            Self::Object { fields, strict } => {
                let Some(map) = val.as_object() else {
                    issues.push((path.to_string(), "需要对象".to_string()));
                    return Value::Null;
                };
                if *strict {
                    for k in map.keys() {
                        if !fields.iter().any(|f| f.name == k.as_str()) {
                            issues.push((
                                path.to_string(),
                                format!("包含不支持的字段 {k}"),
                            ));
                        }
                    }
                }
                let mut out = Map::new();
                if !*strict {
                    for (k, v) in map {
                        if !fields.iter().any(|f| f.name == k.as_str()) {
                            out.insert(k.clone(), v.clone());
                        }
                    }
                }
                for f in fields {
                    match map.get(f.name) {
                        Some(v) => {
                            let sub_p = join_path(f.name);
                            let parsed = f.schema.validate_inner(v, &sub_p, issues);
                            out.insert(f.name.to_string(), parsed);
                        }
                        None => {
                            if let Some(ref def_val) = f.default {
                                out.insert(f.name.to_string(), def_val.clone());
                            } else if !f.optional {
                                let sub_p = join_path(f.name);
                                issues.push((sub_p, "必填字段缺失".to_string()));
                            }
                        }
                    }
                }
                Value::Object(out)
            }
        }
    }
}

// --- Primitive Helpers ---

pub fn s_any_str() -> VSchema {
    VSchema::Str {
        min: None,
        max: None,
        trim: false,
        kind: StrKind::Plain,
    }
}

pub fn s_text() -> VSchema {
    VSchema::Str {
        min: Some(1),
        max: None,
        trim: false,
        kind: StrKind::Plain,
    }
}

pub fn s_str_len(min: usize, max: usize) -> VSchema {
    VSchema::Str {
        min: if min > 0 { Some(min) } else { None },
        max: Some(max),
        trim: false,
        kind: StrKind::Plain,
    }
}

pub fn s_str_max(max: usize) -> VSchema {
    VSchema::Str {
        min: None,
        max: Some(max),
        trim: false,
        kind: StrKind::Plain,
    }
}

pub fn s_http_url() -> VSchema {
    VSchema::Str {
        min: Some(1),
        max: None,
        trim: false,
        kind: StrKind::HttpUrl,
    }
}

pub fn s_url() -> VSchema {
    VSchema::Str {
        min: Some(1),
        max: None,
        trim: false,
        kind: StrKind::Url,
    }
}

pub fn s_iso_dt() -> VSchema {
    VSchema::Str {
        min: Some(1),
        max: None,
        trim: false,
        kind: StrKind::IsoDateTime,
    }
}

pub fn s_ymd() -> VSchema {
    VSchema::Str {
        min: Some(10),
        max: Some(10),
        trim: false,
        kind: StrKind::DateYmd,
    }
}

pub fn s_hm() -> VSchema {
    VSchema::Str {
        min: Some(5),
        max: Some(5),
        trim: false,
        kind: StrKind::ClockHm,
    }
}

pub fn s_hex64() -> VSchema {
    VSchema::Str {
        min: Some(64),
        max: Some(64),
        trim: false,
        kind: StrKind::Hex64,
    }
}

pub fn s_int(min: Option<i64>, max: Option<i64>) -> VSchema {
    VSchema::Int {
        min,
        max,
        coerce: false,
    }
}

pub fn s_version() -> VSchema {
    s_int(Some(1), None)
}

pub fn s_num(min: Option<f64>, max: Option<f64>) -> VSchema {
    VSchema::Num { min, max }
}

pub fn s_arr(item: VSchema, min: Option<usize>, max: Option<usize>) -> VSchema {
    VSchema::Array {
        item: Box::new(item),
        min,
        max,
    }
}

pub fn s_strict_obj(fields: Vec<FieldSpec>) -> VSchema {
    VSchema::Object {
        fields,
        strict: true,
    }
}

// --- Shared Domain Schemas ---

pub fn listing_fields() -> Vec<FieldSpec> {
    vec![
        FieldSpec::opt("q", s_any_str()),
        FieldSpec::opt("cursor", s_any_str()),
        FieldSpec::opt(
            "limit",
            VSchema::Int {
                min: Some(1),
                max: Some(200),
                coerce: true,
            },
        ),
    ]
}

pub fn purpose_enum() -> VSchema {
    VSchema::Enum(vec!["general", "media", "rp", "client"])
}

pub fn protocol_enum() -> VSchema {
    VSchema::Enum(vec!["OpenAI", "OpenAI Responses", "Anthropic", "Gemini"])
}

pub fn usage_enum() -> VSchema {
    VSchema::Enum(USAGE_ENTRIES.iter().map(|&(k, _)| k).collect())
}

pub fn tag_enum() -> VSchema {
    VSchema::Enum(TAG_KEYS.to_vec())
}

pub fn archive_reason_enum() -> VSchema {
    VSchema::Enum(ARCHIVE_ENTRIES.iter().map(|&(k, _)| k).collect())
}

pub fn target_id_enum() -> VSchema {
    VSchema::Enum(vec![
        "newapi",
        "all-api-hub",
        "sillytavern",
        "notion",
        "chrome-bookmarks",
    ])
}

pub fn task_ref_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req("source", s_text()),
        FieldSpec::req("id", s_text()),
    ])
}

pub fn site_fields_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req("name", s_text()),
        FieldSpec::req("websiteUrl", s_http_url()),
        FieldSpec::opt("checkinUrl", s_http_url().nullable()),
        FieldSpec::opt("aliases", s_arr(s_http_url(), None, None)),
        FieldSpec::opt("pinned", VSchema::Bool),
        FieldSpec::opt("note", s_any_str()),
    ])
}

pub fn account_fields_schema() -> VSchema {
    let benefit = s_strict_obj(vec![
        FieldSpec::opt(
            "tz",
            VSchema::Str {
                min: Some(1),
                max: None,
                trim: false,
                kind: StrKind::Timezone,
            },
        ),
        FieldSpec::opt("resetAt", s_hm()),
        FieldSpec::opt(
            "windows",
            s_arr(
                s_strict_obj(vec![
                    FieldSpec::req("start", s_hm()),
                    FieldSpec::req("end", s_hm()),
                ]),
                None,
                None,
            ),
        ),
        FieldSpec::opt("threshold", VSchema::StrOrNum),
        FieldSpec::opt("drops", s_any_str()),
        FieldSpec::opt("releaseTimes", s_arr(s_hm(), None, None)),
        FieldSpec::opt("validity", s_any_str()),
        FieldSpec::opt("dailyLimit", s_num(Some(0.0), None)),
        FieldSpec::opt("balanceMode", VSchema::Enum(vec!["observed", "fixed_daily"])),
        FieldSpec::opt("renewal", VSchema::Enum(vec!["automatic", "checkin"])),
    ]);
    s_strict_obj(vec![
        FieldSpec::req("siteId", s_text()),
        FieldSpec::req("name", s_text()),
        FieldSpec::opt("checkinEnabled", VSchema::Bool.nullable()),
        FieldSpec::opt("enabled", VSchema::Bool.nullable()),
        FieldSpec::opt("quota", VSchema::Enum(vec!["daily", "long"])),
        FieldSpec::opt("benefit", benefit),
        FieldSpec::opt("validUntil", s_iso_dt().nullable()),
        FieldSpec::opt("note", s_any_str()),
    ])
}

pub fn channel_fields_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req("siteId", s_text()),
        FieldSpec::req("accountId", s_text()),
        FieldSpec::req("name", s_text()),
        FieldSpec::req("baseUrl", s_http_url()),
        FieldSpec::opt("protocol", protocol_enum()),
        FieldSpec::opt("purpose", purpose_enum()),
        FieldSpec::opt("usage", usage_enum()),
        FieldSpec::opt("tags", s_arr(tag_enum(), None, None)),
        FieldSpec::opt(
            "capabilities",
            s_arr(VSchema::Enum(vec!["text", "image", "video"]), None, None),
        ),
        FieldSpec::opt(
            "clientRequirements",
            s_strict_obj(vec![
                FieldSpec::opt("client", s_any_str()),
                FieldSpec::opt("note", s_any_str()),
            ]),
        ),
        FieldSpec::opt("models", s_arr(s_text(), None, None)),
        FieldSpec::opt("enabled", VSchema::Bool),
        FieldSpec::opt("mode", VSchema::Enum(vec!["auto", "manual"])),
        FieldSpec::opt("rating", VSchema::Enum(vec!["", "优", "良", "差"])),
        FieldSpec::opt("note", s_any_str()),
        FieldSpec::opt("order", s_int(Some(0), None)),
        FieldSpec::opt("client", s_any_str()),
        FieldSpec::opt(
            "recoveryPolicy",
            s_strict_obj(vec![FieldSpec::req("enabled", VSchema::Bool)]),
        ),
        FieldSpec::opt("gatewayAllowed", VSchema::Bool),
        FieldSpec::opt(
            "management",
            s_strict_obj(vec![
                FieldSpec::opt(
                    "state",
                    VSchema::Enum(vec![
                        "active",
                        "maintenance",
                        "closed",
                        "paused",
                        "removed",
                    ]),
                ),
                FieldSpec::opt("prohibited", VSchema::Bool),
                FieldSpec::opt("fixed", VSchema::Bool),
            ]),
        ),
        FieldSpec::opt(
            "headers",
            s_arr(
                VSchema::Object {
                    fields: vec![
                        FieldSpec::req("name", s_any_str()),
                        FieldSpec::req("value", s_any_str()),
                    ],
                    strict: false,
                },
                None,
                None,
            ),
        ),
    ])
}

pub fn policy_fields_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req("enabled", VSchema::Bool),
        FieldSpec::req("normalHours", s_num(Some(1.0), None)),
        FieldSpec::req("maintenanceHours", s_num(Some(1.0), None)),
        FieldSpec::req("closedHours", s_num(Some(1.0), None)),
        FieldSpec::req("keyRetryHours", s_num(Some(1.0), None)),
        FieldSpec::req("newModelsHours", s_num(Some(1.0), None)),
        FieldSpec::req("archiveAfterDays", s_int(Some(1), Some(365))),
        FieldSpec::req("archiveReviewHours", s_int(Some(24), Some(8760))),
        FieldSpec::req("scanConcurrency", s_int(Some(1), Some(5))),
        FieldSpec::req("unstableSuccesses", s_int(Some(2), Some(10))),
        FieldSpec::req("maxCandidates", s_int(Some(1), Some(20))),
        FieldSpec::req("smokeEnabled", VSchema::Bool),
        FieldSpec::req("smokeMaxTokens", s_int(Some(256), Some(4096))),
        FieldSpec::req("maxEvaluationsPerDay", s_int(Some(1), Some(500))),
        FieldSpec::req(
            "modelRules",
            s_arr(
                s_strict_obj(vec![
                    FieldSpec::req("match", s_text()),
                    FieldSpec::req(
                        "capabilityClass",
                        VSchema::Enum(vec!["strong", "execution"]),
                    ),
                ]),
                Some(1),
                Some(30),
            ),
        ),
        FieldSpec::req("excludedModels", s_any_str()),
        FieldSpec::req("autoApply", VSchema::Bool),
        FieldSpec::req("newApiSourceId", s_text()),
        FieldSpec::req("days", s_int(Some(1), Some(90))),
        FieldSpec::req("samples", s_int(Some(1), None)),
        FieldSpec::req("good", s_num(Some(0.0), Some(100.0))),
        FieldSpec::req("warn", s_num(Some(0.0), Some(100.0))),
    ])
}

pub fn source_fields_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req("name", s_text()),
        FieldSpec::req(
            "kind",
            VSchema::Enum(vec!["newapi", "all-api-hub", "cron", "sillytavern"]),
        ),
        FieldSpec::opt("url", s_http_url().nullable()),
        FieldSpec::opt("enabled", VSchema::Bool),
        FieldSpec::opt("userId", s_int(Some(1), None)),
        FieldSpec::opt("syncEnabled", VSchema::Bool),
        FieldSpec::opt("inventoryMinutes", s_int(Some(1), Some(1440))),
        FieldSpec::opt("callsMinutes", s_int(Some(1), Some(1440))),
    ])
}

pub fn pool_schema() -> VSchema {
    let prio = s_int(Some(-100_000), Some(100_000));
    s_strict_obj(vec![
        FieldSpec::req(
            "name",
            VSchema::Str {
                min: Some(1),
                max: Some(100),
                trim: true,
                kind: StrKind::Plain,
            },
        ),
        FieldSpec::def("enabled", VSchema::Bool, json!(true)),
        FieldSpec::def(
            "scope",
            VSchema::Enum(vec!["all_eligible", "selected"]),
            json!("all_eligible"),
        ),
        FieldSpec::def("channelIds", s_arr(s_text(), None, Some(1000)), json!([])),
        FieldSpec::def(
            "channelPriorities",
            VSchema::Record(Box::new(prio.clone())),
            json!({}),
        ),
        FieldSpec::def(
            "modelPriorities",
            VSchema::Record(Box::new(prio)),
            json!({}),
        ),
        FieldSpec::def("allowUnverified", VSchema::Bool, json!(true)),
        FieldSpec::def("cooldownMinutes", s_int(Some(1), Some(1440)), json!(30)),
        FieldSpec::def("maxAttempts", s_int(Some(1), Some(24)), json!(6)),
    ])
}

pub fn binding_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req("taskRef", task_ref_schema()),
        FieldSpec::opt("poolId", s_text().nullable()),
        FieldSpec::opt("channelId", s_text()),
        FieldSpec::opt("modelId", s_text()),
        FieldSpec::def("enabled", VSchema::Bool, json!(true)),
        FieldSpec::def(
            "unavailable",
            VSchema::Enum(vec!["original", "skip"]),
            json!("original"),
        ),
        FieldSpec::def(
            "capabilityClass",
            VSchema::Enum(vec!["strong", "execution", "unclassified"]),
            json!("unclassified"),
        ),
        FieldSpec::def("discoverNewModels", VSchema::Bool, json!(false)),
        FieldSpec::def("validationOnly", VSchema::Bool, json!(false)),
    ])
}

pub fn rp_edit_fields(extra: Option<FieldSpec>) -> VSchema {
    let mut fields = Vec::new();
    if let Some(ex) = extra {
        fields.push(ex);
    }
    fields.extend([
        FieldSpec::req("version", s_version()),
        FieldSpec::req("channelVersion", s_version()),
        FieldSpec::def(
            "binding",
            s_strict_obj(vec![
                FieldSpec::opt("name", s_text()),
                FieldSpec::opt("selectedModel", s_any_str()),
                FieldSpec::opt("enabled", VSchema::Bool),
                FieldSpec::opt("order", s_int(Some(0), None)),
                FieldSpec::opt("note", s_any_str()),
            ]),
            json!({}),
        ),
        FieldSpec::def(
            "channel",
            s_strict_obj(vec![
                FieldSpec::opt("baseUrl", s_url()),
                FieldSpec::opt("protocol", protocol_enum()),
            ]),
            json!({}),
        ),
        FieldSpec::opt("resolve", VSchema::Enum(vec!["center", "local", "merge"])),
    ]);
    s_strict_obj(fields)
}

// --- Direct Transport Schemas ---

pub fn access_schema() -> VSchema {
    VSchema::Object {
        fields: vec![
            FieldSpec::req(
                "role",
                VSchema::Enum(vec!["read", "manage", "ingest", "cron", "rp", "connector"]),
            ),
            FieldSpec::opt("sourceId", s_any_str()),
            FieldSpec::opt("channelIds", s_arr(s_any_str(), None, None)),
            FieldSpec::opt("rpInstanceId", s_str_len(1, 160)),
            FieldSpec::opt("rpUserId", s_str_len(1, 160)),
            FieldSpec::opt("rpRegistration", VSchema::Bool),
            FieldSpec::opt(
                "target",
                VSchema::Enum(vec!["all-api-hub", "chrome-bookmarks", "sillytavern"]),
            ),
        ],
        strict: false,
    }
}

pub fn connector_receipt_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req("id", s_any_str()),
        FieldSpec::req("lease", s_any_str()),
        FieldSpec::req(
            "state",
            VSchema::Enum(vec!["applied", "failed", "waiting", "conflict"]),
        ),
        FieldSpec::opt("remoteId", s_any_str()),
        FieldSpec::opt(
            "snapshot",
            VSchema::Record(Box::new(VSchema::Any)).nullable(),
        ),
        FieldSpec::opt("reason", s_str_max(400)),
    ])
}

pub fn account_event_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req("eventId", s_text()),
        FieldSpec::req("kind", VSchema::Enum(vec!["account", "checkin"])),
        FieldSpec::req("accountId", s_text()),
        FieldSpec::req("occurredAt", s_iso_dt()),
        FieldSpec::req(
            "site",
            VSchema::Object {
                fields: vec![
                    FieldSpec::req("name", s_any_str()),
                    FieldSpec::req("url", s_url()),
                    FieldSpec::opt("checkinUrl", s_url()),
                ],
                strict: false,
            },
        ),
        FieldSpec::req("name", s_any_str()),
        FieldSpec::opt("balance", s_num(None, None).nullable()),
        FieldSpec::opt("dailyBalance", s_num(Some(0.0), None).nullable()),
        FieldSpec::opt("longBalance", s_num(Some(0.0), None).nullable()),
        FieldSpec::opt("unit", s_any_str()),
        FieldSpec::opt("status", s_any_str()),
        FieldSpec::opt("businessDate", s_ymd()),
        FieldSpec::opt("timezone", s_any_str()),
        FieldSpec::opt("method", s_any_str()),
        FieldSpec::opt(
            "result",
            VSchema::Enum(vec![
                "成功",
                "已签到",
                "失败",
                "待确认",
                "需登录",
                "需人工操作",
                "未执行",
                "无法签到",
                "无需签到",
            ]),
        ),
        FieldSpec::opt("reason", s_any_str()),
        FieldSpec::opt("reward", s_any_str()),
    ])
}

pub fn ingest_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::opt("source", s_any_str()),
        FieldSpec::req("events", s_arr(account_event_schema(), Some(1), Some(200))),
    ])
}

pub fn hub_inventory_schema() -> VSchema {
    let account = s_strict_obj(vec![
        FieldSpec::req("id", s_text()),
        FieldSpec::req("name", s_any_str()),
        FieldSpec::req(
            "site",
            s_strict_obj(vec![
                FieldSpec::req("name", s_any_str()),
                FieldSpec::req("url", s_http_url()),
                FieldSpec::opt("checkinUrl", s_http_url()),
            ]),
        ),
        FieldSpec::req("observedAt", s_iso_dt()),
        FieldSpec::req("balance", s_num(None, None).nullable()),
        FieldSpec::opt("dailyBalance", s_num(Some(0.0), None).nullable()),
        FieldSpec::opt("longBalance", s_num(Some(0.0), None).nullable()),
        FieldSpec::req("unit", s_any_str()),
        FieldSpec::req("enabled", VSchema::Bool),
        FieldSpec::req("siteType", s_any_str()),
        FieldSpec::opt(
            "health",
            s_strict_obj(vec![
                FieldSpec::req("status", s_any_str()),
                FieldSpec::opt("reason", s_any_str()),
                FieldSpec::opt("code", s_any_str()),
            ]),
        ),
        FieldSpec::req(
            "checkin",
            s_strict_obj(vec![
                FieldSpec::req("enabled", VSchema::Bool),
                FieldSpec::opt("customUrl", s_any_str().nullable()),
                FieldSpec::opt("configured", VSchema::Bool),
                FieldSpec::opt("availability", VSchema::Enum(vec!["enabled", "disabled"])),
                FieldSpec::opt("ineligibleReason", VSchema::Enum(vec!["balance_threshold"])),
                FieldSpec::opt("statusObservedAt", s_iso_dt()),
                FieldSpec::opt("businessDate", s_ymd()),
                FieldSpec::opt("supported", VSchema::Bool),
                FieldSpec::opt(
                    "supportStatus",
                    VSchema::Enum(vec!["supported", "unsupported", "unknown"]),
                ),
                FieldSpec::opt("lastCheckInDate", s_any_str()),
                FieldSpec::opt("isCheckedInToday", VSchema::Bool),
            ]),
        ),
    ]);
    s_strict_obj(vec![
        FieldSpec::req("eventId", s_text()),
        FieldSpec::req("occurredAt", s_iso_dt()),
        FieldSpec::req("deviceId", s_text()),
        FieldSpec::req("accounts", s_arr(account, None, Some(1000))),
        FieldSpec::def("removedAccountIds", s_arr(s_any_str(), None, None), json!([])),
    ])
}

pub fn hub_credentials_schema() -> VSchema {
    let cred = s_strict_obj(vec![
        FieldSpec::req("id", s_text()),
        FieldSpec::req("name", s_any_str()),
        FieldSpec::req("baseUrl", s_http_url()),
        FieldSpec::req("protocol", protocol_enum()),
        FieldSpec::opt("key", s_text()),
        FieldSpec::opt("headers", VSchema::Record(Box::new(s_any_str()))),
        FieldSpec::req("enabled", VSchema::Bool),
        FieldSpec::req("models", s_arr(s_any_str(), None, None)),
        FieldSpec::opt("allowedModelIds", s_arr(s_any_str(), None, None).nullable()),
        FieldSpec::req("secretState", VSchema::Enum(vec!["present", "unavailable"])),
    ]);
    s_strict_obj(vec![
        FieldSpec::req("eventId", s_text()),
        FieldSpec::req("occurredAt", s_iso_dt()),
        FieldSpec::req("accountId", s_text()),
        FieldSpec::req("complete", VSchema::Bool),
        FieldSpec::opt("error", s_str_max(400)),
        FieldSpec::req("credentials", s_arr(cred, None, Some(500))),
    ])
}

pub fn bookmark_inventory_schema() -> VSchema {
    let item = s_strict_obj(vec![
        FieldSpec::req("bookmarkId", s_any_str()),
        FieldSpec::req("title", s_any_str()),
        FieldSpec::req("url", s_http_url()),
        FieldSpec::req("usage", VSchema::Enum(vec!["rp", "image"])),
        FieldSpec::req("path", s_arr(s_any_str(), None, None)),
    ]);
    s_strict_obj(vec![
        FieldSpec::req("deviceId", s_text()),
        FieldSpec::req("items", s_arr(item, None, Some(1000))),
    ])
}

pub fn bookmark_outcome_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req(
            "state",
            VSchema::Enum(vec![
                "imported",
                "needs_model",
                "waiting_login",
                "waiting_security",
                "unsupported",
                "failed",
            ]),
        ),
        FieldSpec::opt("accountExternalId", s_any_str()),
        FieldSpec::opt("reason", s_str_max(500)),
        FieldSpec::opt(
            "api",
            VSchema::Object {
                fields: vec![
                    FieldSpec::req("available", VSchema::Bool),
                    FieldSpec::opt("reason", s_str_max(500)),
                ],
                strict: false,
            },
        ),
    ])
}

pub fn bookmark_claim_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req("runId", s_text()),
        FieldSpec::def("limit", s_int(Some(1), Some(5)), json!(3)),
    ])
}

pub fn bookmark_result_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req("runId", s_any_str()),
        FieldSpec::req(
            "state",
            VSchema::Enum(vec![
                "waiting_login",
                "waiting_security",
                "unsupported",
                "failed",
                "needs_model",
            ]),
        ),
        FieldSpec::req("reason", s_str_max(500)),
        FieldSpec::opt("recipe", VSchema::Record(Box::new(VSchema::Any))),
        FieldSpec::opt(
            "api",
            VSchema::Object {
                fields: vec![
                    FieldSpec::req("available", VSchema::Bool),
                    FieldSpec::opt("reason", s_any_str()),
                ],
                strict: false,
            },
        ),
    ])
}

pub fn task_catalog_schema() -> VSchema {
    let task = s_strict_obj(vec![
        FieldSpec::req("id", s_any_str()),
        FieldSpec::req("name", s_any_str()),
        FieldSpec::req("enabled", VSchema::Bool),
        FieldSpec::opt("schedule", VSchema::Any),
        FieldSpec::opt("timezone", s_any_str()),
        FieldSpec::req("supportsRunConfig", VSchema::Bool),
        FieldSpec::opt("requiresBookmarkWork", VSchema::Bool),
        FieldSpec::opt(
            "tags",
            s_arr(VSchema::Enum(vec!["channel_test"]), None, Some(1)),
        ),
        FieldSpec::req("supportsResult", VSchema::Bool),
        FieldSpec::opt("supportsPreview", VSchema::Bool),
        FieldSpec::opt("supportsScheduledRunConfig", VSchema::Bool),
        FieldSpec::opt(
            "requiredCapabilities",
            s_arr(VSchema::Enum(vec!["vision", "tool_calling"]), None, None),
        ),
        FieldSpec::opt("purpose", VSchema::Enum(vec!["code", "chat", "other"])),
        FieldSpec::opt("client", s_any_str()),
        FieldSpec::opt("nsfw", VSchema::Bool),
        FieldSpec::opt(
            "capabilityClass",
            VSchema::Enum(vec!["strong", "execution", "unclassified"]),
        ),
    ]);
    s_strict_obj(vec![FieldSpec::req("tasks", s_arr(task, None, None))])
}

pub fn prepare_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req("taskId", s_text()),
        FieldSpec::req("runId", s_text()),
        FieldSpec::opt("bindingId", s_any_str()),
        FieldSpec::def(
            "executionMode",
            VSchema::Enum(vec!["preview", "scheduled"]),
            json!("scheduled"),
        ),
        FieldSpec::opt("excludedOfferings", s_arr(s_text(), None, Some(24))),
        FieldSpec::opt("poolRunId", s_str_len(1, 100)),
    ])
}

pub fn task_result_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req("runId", s_any_str()),
        FieldSpec::req("actualChannelId", s_any_str()),
        FieldSpec::req("actualModelId", s_any_str()),
        FieldSpec::req(
            "result",
            VSchema::Enum(vec!["success", "failure", "cancelled", "unknown"]),
        ),
        FieldSpec::req("occurredAt", s_iso_dt()),
        FieldSpec::def("usedFallback", VSchema::Bool, json!(false)),
        FieldSpec::opt(
            "acceptance",
            VSchema::Enum(vec!["passed", "failed", "unknown"]),
        ),
        FieldSpec::opt(
            "capabilityClass",
            VSchema::Enum(vec!["strong", "execution", "unclassified"]),
        ),
        FieldSpec::opt("requestId", s_any_str()),
        FieldSpec::opt("artifactRef", s_str_max(500)),
        FieldSpec::opt("errorSummary", s_str_max(400)),
        FieldSpec::opt("materialDate", s_ymd()),
        FieldSpec::opt("acceptanceChecks", VSchema::Record(Box::new(VSchema::Bool))),
        FieldSpec::opt(
            "errorType",
            VSchema::Enum(vec![
                "rate",
                "quota",
                "key",
                "account",
                "input",
                "cancelled",
                "upstream",
            ]),
        ),
        FieldSpec::opt("latencyMs", s_num(Some(0.0), None)),
    ])
}

pub fn rp_snapshot_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req("name", s_str_len(1, 300)),
        FieldSpec::req("baseUrl", s_url()),
        FieldSpec::req("protocol", protocol_enum()),
        FieldSpec::def("selectedModel", s_str_max(300), json!("")),
        FieldSpec::req("order", s_int(Some(0), None)),
        FieldSpec::def("enabled", VSchema::Bool, json!(true)),
        FieldSpec::def("note", s_str_max(4000), json!("")),
        FieldSpec::def("credentialFingerprint", s_hex64().nullable(), Value::Null),
    ])
}

pub fn rp_inventory_schema() -> VSchema {
    let profile = s_strict_obj(vec![
        FieldSpec::req("nativeConnectionId", s_str_len(1, 160)),
        FieldSpec::req("snapshot", rp_snapshot_schema().nullable()),
        FieldSpec::opt("error", s_str_max(400)),
    ]);
    s_strict_obj(vec![
        FieldSpec::req("eventId", s_str_len(1, 160)),
        FieldSpec::req("profiles", s_arr(profile, None, Some(2000))),
        FieldSpec::def(
            "removedIds",
            s_arr(s_str_len(1, 160), None, None),
            json!([]),
        ),
    ])
}

pub fn rp_save_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req("eventId", s_str_len(1, 160)),
        FieldSpec::req("nativeConnectionId", s_str_len(1, 160)),
        FieldSpec::req("localRevision", s_int(Some(1), None)),
        FieldSpec::req("baseChannelVersion", s_version()),
        FieldSpec::req("baseBindingVersion", s_version()),
        FieldSpec::req("snapshot", rp_snapshot_schema()),
    ])
}

pub fn rp_credential_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req("eventId", s_str_len(1, 160)),
        FieldSpec::req("nativeConnectionId", s_str_len(1, 160)),
        FieldSpec::req("baseChannelVersion", s_version()),
        FieldSpec::req("baseBindingVersion", s_version()),
        FieldSpec::req("credential", s_str_len(1, 32_000)),
    ])
}

pub fn rp_archive_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req("nativeConnectionId", s_str_len(1, 160)),
        FieldSpec::req("channelVersion", s_version()),
        FieldSpec::req("reason", archive_reason_enum()),
        FieldSpec::opt("note", s_any_str()),
    ])
}

pub fn rp_resolve_schema() -> VSchema {
    rp_edit_fields(Some(FieldSpec::req(
        "nativeConnectionId",
        s_str_len(1, 160),
    )))
}

pub fn rp_call_v2_schema() -> VSchema {
    let ev = s_strict_obj(vec![
        FieldSpec::req("eventId", s_str_len(1, 160)),
        FieldSpec::opt("profileId", s_str_len(1, 160)),
        FieldSpec::req("model", s_str_max(300)),
        FieldSpec::opt("baseUrl", s_url()),
        FieldSpec::opt("protocol", protocol_enum()),
        FieldSpec::req("credentialFingerprint", s_hex64().nullable()),
        FieldSpec::opt("credentialVerified", VSchema::Bool),
        FieldSpec::req("occurredAt", s_iso_dt()),
        FieldSpec::req("origin", VSchema::Enum(vec!["live"])),
        FieldSpec::req(
            "result",
            VSchema::Enum(vec!["pending", "success", "failure", "cancelled", "unknown"]),
        ),
        FieldSpec::opt("latency", s_num(Some(0.0), None)),
        FieldSpec::opt("ttft", s_num(Some(0.0), None)),
        FieldSpec::opt("isStream", VSchema::Bool),
        FieldSpec::opt("inputTokens", s_int(Some(0), None)),
        FieldSpec::opt("outputTokens", s_int(Some(0), None)),
        FieldSpec::opt("tokenBasis", VSchema::Enum(vec!["provider"])),
        FieldSpec::opt(
            "errorType",
            VSchema::Enum(vec![
                "rate",
                "quota",
                "key",
                "account",
                "input",
                "cancelled",
                "upstream",
            ]),
        ),
        FieldSpec::opt("statusCode", s_int(Some(100), Some(599))),
        FieldSpec::opt(
            "streamStatus",
            VSchema::Enum(vec![
                "completed",
                "disconnected",
                "failed",
                "cancelled",
                "unknown",
            ]),
        ),
    ]);
    s_strict_obj(vec![FieldSpec::req("events", s_arr(ev, Some(1), Some(100)))])
}

pub fn rp_call_v1_schema() -> VSchema {
    let ev = s_strict_obj(vec![
        FieldSpec::req("eventId", s_str_len(1, 160)),
        FieldSpec::opt("profileId", s_str_max(160)),
        FieldSpec::opt("channelId", s_any_str()),
        FieldSpec::opt("baseUrl", s_url()),
        FieldSpec::opt("protocol", protocol_enum()),
        FieldSpec::req("model", s_str_max(300)),
        FieldSpec::req("occurredAt", s_iso_dt()),
        FieldSpec::req("origin", VSchema::Enum(vec!["live", "history"])),
        FieldSpec::req(
            "result",
            VSchema::Enum(vec!["pending", "success", "failure", "cancelled", "unknown"]),
        ),
        FieldSpec::opt("latency", s_num(Some(0.0), None).nullable()),
        FieldSpec::opt("ttft", s_num(Some(0.0), None).nullable()),
        FieldSpec::opt("isStream", VSchema::Bool),
        FieldSpec::opt("inputTokens", s_int(Some(0), None)),
        FieldSpec::opt("outputTokens", s_int(Some(0), None)),
        FieldSpec::opt(
            "tokenBasis",
            VSchema::Enum(vec!["provider", "local_estimate"]),
        ),
        FieldSpec::opt(
            "errorType",
            VSchema::Enum(vec![
                "rate",
                "quota",
                "key",
                "account",
                "input",
                "cancelled",
                "upstream",
            ]),
        ),
        FieldSpec::opt("statusCode", s_int(Some(100), Some(599))),
        FieldSpec::opt(
            "streamStatus",
            VSchema::Enum(vec![
                "completed",
                "disconnected",
                "failed",
                "cancelled",
                "unknown",
            ]),
        ),
    ]);
    s_strict_obj(vec![
        FieldSpec::req("device", s_str_len(1, 160)),
        FieldSpec::req("events", s_arr(ev, Some(1), Some(100))),
    ])
}

pub fn legacy_rp_saved_schema() -> VSchema {
    s_strict_obj(vec![
        FieldSpec::req("eventId", s_text()),
        FieldSpec::req("expectedVersion", s_int(None, None)),
        FieldSpec::opt("credential", s_text()),
        FieldSpec::req(
            "patch",
            s_strict_obj(vec![
                FieldSpec::opt("name", s_any_str()),
                FieldSpec::opt("order", s_int(Some(0), None)),
                FieldSpec::opt("enabled", VSchema::Bool),
                FieldSpec::req("baseUrl", s_url()),
                FieldSpec::req("protocol", protocol_enum()),
                FieldSpec::req("models", s_arr(s_any_str(), None, None)),
            ]),
        ),
        FieldSpec::req("profileId", s_any_str()),
        FieldSpec::req("device", s_any_str()),
        FieldSpec::opt("current", VSchema::Bool),
    ])
}

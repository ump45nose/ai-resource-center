use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use regex_lite::Regex;
use serde_json::{json, Map, Value};
use std::fmt;
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct Problem {
    pub status: u16,
    pub code: String,
    pub message: String,
    pub details: Option<Box<Value>>,
    pub internal: bool,
}

impl Problem {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            code: format!("http_{status}"),
            message: message.into(),
            details: None,
            internal: false,
        }
    }

    pub fn with_code(
        status: u16,
        message: impl Into<String>,
        details: Option<Value>,
        code: impl Into<String>,
    ) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            details: details.map(Box::new),
            internal: false,
        }
    }

    pub fn with_details(status: u16, message: impl Into<String>, details: Value) -> Self {
        Self {
            status,
            code: format!("http_{status}"),
            message: message.into(),
            details: Some(Box::new(details)),
            internal: false,
        }
    }

    pub fn validation(issues: &[(String, String)]) -> Self {
        let joined = issues
            .iter()
            .map(|(path, msg)| {
                if path.is_empty() {
                    msg.clone()
                } else {
                    format!("{path}：{msg}")
                }
            })
            .collect::<Vec<_>>()
            .join("；");
        Self::new(400, format!("参数不正确：{joined}"))
    }

    pub fn version_conflict(message: impl Into<String>, current_version: i64) -> Self {
        Self::with_code(
            409,
            message,
            Some(json!({ "currentVersion": current_version })),
            "version_conflict",
        )
    }

    pub fn internal(err: impl fmt::Display) -> Self {
        Self {
            status: 500,
            code: "http_500".to_string(),
            message: err.to_string(),
            details: None,
            internal: true,
        }
    }

    pub fn formatted_message(&self) -> String {
        if self.status >= 500 && self.internal {
            "服务处理失败".to_string()
        } else {
            redact_error_text(&self.message)
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for Problem {}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        if self.status >= 500 && self.internal {
            eprintln!("Internal error: {}", self.message);
        }
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut body = Map::new();
        body.insert("code".to_string(), Value::String(self.code.clone()));
        body.insert(
            "message".to_string(),
            Value::String(self.formatted_message()),
        );
        if let Some(details) = &self.details {
            let clean = public_value(details);
            if !clean.is_null() {
                body.insert("details".to_string(), clean);
            }
        }
        (status, axum::Json(Value::Object(body))).into_response()
    }
}

pub fn redact_error_text(text: &str) -> String {
    static SK_RE: OnceLock<Regex> = OnceLock::new();
    let re = SK_RE.get_or_init(|| Regex::new(r"\bsk-[A-Za-z0-9_-]+").unwrap());
    let replaced = re.replace_all(text, "[凭据已隐藏]");
    replaced.chars().take(400).collect()
}

const PUBLIC_HIDDEN_KEYS: &[&str] = &[
    "key",
    "credential",
    "headerValues",
    "apiKey",
    "password",
    "token",
    "credentialId",
    "credentialHeadersId",
    "pendingCredentialId",
    "nativeCredentialRef",
    "headers",
    "header_override",
    "parameter_override",
    "setting",
];

pub fn public_value(value: &Value) -> Value {
    match value {
        Value::Array(arr) => Value::Array(arr.iter().map(public_value).collect()),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if k == "applied" && v.is_object() {
                    continue;
                }
                if PUBLIC_HIDDEN_KEYS.contains(&k.as_str()) {
                    continue;
                }
                out.insert(k.clone(), public_value(v));
            }
            Value::Object(out)
        }
        _ => value.clone(),
    }
}

const SECRET_NORMALIZED_KEYS: &[&str] = &[
    "key",
    "apikey",
    "xapikey",
    "credential",
    "credentialid",
    "credentialheadersid",
    "pendingcredentialid",
    "nativecredentialref",
    "nativecredentialreference",
    "token",
    "accesstoken",
    "refreshtoken",
    "password",
    "secret",
    "authorization",
    "proxyauthorization",
    "cookie",
    "cookies",
    "headers",
    "headervalues",
    "headeroverride",
    "parameteroverride",
    "setting",
];

fn normalize_secret_key(key: &str) -> String {
    key.chars()
        .filter(|c| *c != '-' && *c != '_')
        .flat_map(|c| c.to_lowercase())
        .collect()
}

pub fn without_secrets(value: &Value) -> Value {
    match value {
        Value::Array(arr) => Value::Array(arr.iter().map(without_secrets).collect()),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                let norm = normalize_secret_key(k);
                if SECRET_NORMALIZED_KEYS.contains(&norm.as_str()) {
                    continue;
                }
                out.insert(k.clone(), without_secrets(v));
            }
            Value::Object(out)
        }
        _ => value.clone(),
    }
}

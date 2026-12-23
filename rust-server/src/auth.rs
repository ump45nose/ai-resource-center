use crate::canonical::sha256_hex;
use crate::errors::Problem;
use crate::store::Store;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::Utc;
use rand::RngCore;
use rusqlite::{params, OptionalExtension};
use scrypt::{scrypt, Params as ScryptParams};
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use subtle::ConstantTimeEq;

#[derive(Debug, Clone)]
pub struct AuthContext {
    pub role: String,
    pub scope: Value,
}

impl AuthContext {
    pub fn scope_str(&self, key: &str) -> Option<&str> {
        self.scope.get(key).and_then(Value::as_str)
    }

    pub fn scope_bool(&self, key: &str) -> bool {
        self.scope
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub fn scope_channel_ids(&self) -> Vec<String> {
        self.scope
            .get("channelIds")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn scrypt_32(password: &str, salt_str: &str) -> Result<[u8; 32], Problem> {
    // Node crypto.scryptSync(password, salt, 32) uses N=16384 (log_n=14), r=8, p=1, dkLen=32,
    // encoding both password and salt string as UTF-8 bytes.
    let params = ScryptParams::new(14, 8, 1, 32).map_err(Problem::internal)?;
    let mut out = [0u8; 32];
    scrypt(password.as_bytes(), salt_str.as_bytes(), &params, &mut out)
        .map_err(Problem::internal)?;
    // Return temporary 16 MB scrypt scratch buffer back to OS immediately.
    unsafe {
        libc::malloc_trim(0);
    }
    Ok(out)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn hex_decode_32(hex_str: &str) -> Option<[u8; 32]> {
    if hex_str.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&hex_str[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

pub fn bootstrap(store: &mut Store, dir: &Path) -> Result<(), Problem> {
    if store.setting("password").is_some() {
        return Ok(());
    }
    let mut pw_bytes = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut pw_bytes);
    let password = URL_SAFE_NO_PAD.encode(pw_bytes);

    let mut salt_bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt_bytes);
    let salt = hex_encode(&salt_bytes);

    let digest = hex_encode(&scrypt_32(&password, &salt)?);
    store.set_setting(
        "password",
        &json!({
            "salt": salt,
            "digest": digest,
        }),
    )?;

    let pw_path = dir.join("admin-password");
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(pw_path)
        .map_err(Problem::internal)?;
    f.write_all(password.as_bytes())
        .map_err(Problem::internal)?;
    Ok(())
}

pub fn login(store: &mut Store, password: &str) -> Result<String, Problem> {
    let Some(p) = store.setting("password") else {
        return Err(Problem::new(401, "登录凭据不正确"));
    };
    let Some(salt) = p.get("salt").and_then(Value::as_str) else {
        return Err(Problem::new(401, "登录凭据不正确"));
    };
    let Some(digest_hex) = p.get("digest").and_then(Value::as_str) else {
        return Err(Problem::new(401, "登录凭据不正确"));
    };
    let Some(expected) = hex_decode_32(digest_hex) else {
        return Err(Problem::new(401, "登录凭据不正确"));
    };
    let actual = scrypt_32(password, salt)?;
    if actual.ct_eq(&expected).unwrap_u8() != 1 {
        return Err(Problem::new(401, "登录凭据不正确"));
    }
    let expires_at = Utc::now().timestamp_millis() + 8 * 3_600_000;
    issue_token(store, "admin", &json!({}), Some(expires_at))
}

pub fn issue_token(
    store: &mut Store,
    role: &str,
    scope: &Value,
    expires_at: Option<i64>,
) -> Result<String, Problem> {
    let mut raw = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut raw);
    let token = URL_SAFE_NO_PAD.encode(raw);
    let token_hash = sha256_hex(token.as_bytes());
    let scope_str = serde_json::to_string(scope).map_err(Problem::internal)?;
    store
        .db
        .prepare_cached("INSERT INTO auth VALUES(?,?,?,?)")
        .map_err(Problem::internal)?
        .execute(params![token_hash, role, scope_str, expires_at])
        .map_err(Problem::internal)?;
    Ok(token)
}

pub fn revoke_token(store: &mut Store, raw_token: &str) {
    let token_hash = sha256_hex(raw_token.as_bytes());
    let _ = store
        .db
        .execute("DELETE FROM auth WHERE token_hash=?", params![token_hash]);
}

pub fn authenticate(store: &Store, raw_token: Option<&str>) -> Result<AuthContext, Problem> {
    let Some(raw) = raw_token.filter(|s| !s.is_empty()) else {
        return Err(Problem::new(401, "请登录或提供有效访问凭据"));
    };
    let token_hash = sha256_hex(raw.as_bytes());
    let mut stmt = store
        .db
        .prepare_cached("SELECT role,scope,expires_at FROM auth WHERE token_hash=?")
        .map_err(Problem::internal)?;
    let row: Option<(String, String, Option<i64>)> = stmt
        .query_row(params![token_hash], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()
        .map_err(Problem::internal)?;
    let Some((role, scope_str, expires_at)) = row else {
        return Err(Problem::new(401, "请登录或提供有效访问凭据"));
    };
    if let Some(exp) = expires_at {
        if exp < Utc::now().timestamp_millis() {
            return Err(Problem::new(401, "请登录或提供有效访问凭据"));
        }
    }
    let scope = serde_json::from_str(&scope_str).unwrap_or_else(|_| json!({}));
    Ok(AuthContext { role, scope })
}

pub fn authorize(auth: &AuthContext, write: bool) -> Result<(), Problem> {
    if auth.role == "admin" || auth.role == "manage" || (!write && auth.role == "read") {
        return Ok(());
    }
    Err(Problem::new(403, "凭据没有该操作权限"))
}

pub fn source_identity(auth: &AuthContext, expected_role: &str) -> Result<String, Problem> {
    if auth.role != "admin" && auth.role != expected_role {
        return Err(Problem::new(403, "来源凭据没有该上报权限"));
    }
    let id = auth
        .scope_str("sourceId")
        .or_else(|| auth.scope_str("source"))
        .or_else(|| {
            if auth.role == "ingest" {
                Some("all-api-hub")
            } else {
                None
            }
        });
    match id.filter(|s| !s.is_empty()) {
        Some(s) => Ok(s.to_string()),
        None => Err(Problem::new(403, "来源凭据未绑定 sourceId")),
    }
}

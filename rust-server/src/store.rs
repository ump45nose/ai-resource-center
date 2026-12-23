use crate::canonical::{now_iso, sha256_hex};
use crate::errors::Problem;
use aes_gcm::aead::{AeadInPlace, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce, Tag};
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use rand::RngCore;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub struct Store {
    pub db: Connection,
    pub key: [u8; 32],
    pub revision: u64,
    pub dir: PathBuf,
    in_tx: bool,
    aborted: Option<Problem>,
}

impl Store {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, Problem> {
        let dir = dir.as_ref().to_path_buf();
        if !dir.exists() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .map_err(Problem::internal)?;
        }
        let key_path = dir.join("master.key");
        let db_path = dir.join("center.sqlite");
        if db_path.exists() && !key_path.exists() {
            return Err(Problem::internal(
                "数据库存在但 master.key 缺失，请恢复配套密钥",
            ));
        }
        if !key_path.exists() {
            let mut raw = [0u8; 32];
            rand::thread_rng().fill_bytes(&mut raw);
            let mut f = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&key_path)
                .map_err(Problem::internal)?;
            f.write_all(&raw).map_err(Problem::internal)?;
        }
        let key_bytes = fs::read(&key_path).map_err(Problem::internal)?;
        if key_bytes.len() != 32 {
            return Err(Problem::internal("master.key 长度必须为 32 字节"));
        }
        let mut key = [0u8; 32];
        key.copy_from_slice(&key_bytes);

        let db = Connection::open(&db_path).map_err(Problem::internal)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA foreign_keys=ON;
             PRAGMA busy_timeout=5000;
             PRAGMA cache_size=-1024;
             CREATE TABLE IF NOT EXISTS entities(kind TEXT NOT NULL,id TEXT NOT NULL,data TEXT NOT NULL,version INTEGER NOT NULL DEFAULT 1,PRIMARY KEY(kind,id));
             CREATE TABLE IF NOT EXISTS refs(source TEXT NOT NULL,kind TEXT NOT NULL,external_id TEXT NOT NULL,id TEXT NOT NULL,PRIMARY KEY(source,kind,external_id));
             CREATE TABLE IF NOT EXISTS credentials(id TEXT PRIMARY KEY,value TEXT NOT NULL,fingerprint TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS events(id TEXT PRIMARY KEY,account_id TEXT NOT NULL,occurred_at TEXT NOT NULL,business_date TEXT NOT NULL,data TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS events_account_date ON events(account_id,business_date);
             CREATE TABLE IF NOT EXISTS calls(source TEXT NOT NULL,source_id TEXT NOT NULL,channel_id TEXT NOT NULL,model TEXT NOT NULL,occurred_at TEXT NOT NULL,result TEXT NOT NULL,error_type TEXT,latency REAL,ttft REAL,request_id TEXT,token_id TEXT,stream_status TEXT,summary TEXT,PRIMARY KEY(source,source_id));
             CREATE INDEX IF NOT EXISTS calls_channel_time ON calls(channel_id,occurred_at);
             CREATE TABLE IF NOT EXISTS actions(id TEXT PRIMARY KEY,target TEXT NOT NULL,occurred_at TEXT NOT NULL,data TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS auth(token_hash TEXT PRIMARY KEY,role TEXT NOT NULL,scope TEXT NOT NULL,expires_at INTEGER);
             CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY,data TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS receipts(source TEXT NOT NULL,event_id TEXT NOT NULL,data TEXT NOT NULL,PRIMARY KEY(source,event_id));
             CREATE TABLE IF NOT EXISTS requests(scope TEXT NOT NULL,request_id TEXT NOT NULL,input TEXT NOT NULL,result TEXT NOT NULL,PRIMARY KEY(scope,request_id));",
        )
        .map_err(Problem::internal)?;

        let existing_cols: HashSet<String> = {
            let mut stmt = db
                .prepare("PRAGMA table_info(calls)")
                .map_err(Problem::internal)?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .map_err(Problem::internal)?;
            let mut set = HashSet::new();
            for r in rows {
                set.insert(r.map_err(Problem::internal)?);
            }
            set
        };
        for (col, ty) in [
            ("upstream_channel", "TEXT"),
            ("application", "TEXT"),
            ("input_tokens", "INTEGER"),
            ("output_tokens", "INTEGER"),
            ("is_stream", "INTEGER"),
            ("group_name", "TEXT"),
            ("token_basis", "TEXT"),
            ("origin", "TEXT"),
            ("legacy_import", "INTEGER NOT NULL DEFAULT 0"),
        ] {
            if !existing_cols.contains(col) {
                db.execute(&format!("ALTER TABLE calls ADD COLUMN {col} {ty}"), [])
                    .map_err(Problem::internal)?;
            }
        }
        db.execute_batch(
            "CREATE INDEX IF NOT EXISTS calls_time ON calls(occurred_at);
             CREATE INDEX IF NOT EXISTS calls_source_channel ON calls(source,upstream_channel);",
        )
        .map_err(Problem::internal)?;

        Ok(Self {
            db,
            key,
            revision: 0,
            dir,
            in_tx: false,
            aborted: None,
        })
    }

    pub fn is_in_transaction(&self) -> bool {
        self.in_tx
    }

    pub fn transaction<T, F>(&mut self, f: F) -> Result<T, Problem>
    where
        F: FnOnce(&mut Self) -> Result<T, Problem>,
    {
        if self.in_tx {
            match f(self) {
                Ok(v) => return Ok(v),
                Err(err) => {
                    self.aborted = Some(err.clone());
                    return Err(err);
                }
            }
        }
        self.db
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(Problem::internal)?;
        self.in_tx = true;
        self.aborted = None;

        let res = f(self);
        match res {
            Ok(val) => {
                if let Some(aborted_err) = self.aborted.take() {
                    let _ = self.db.execute_batch("ROLLBACK");
                    self.in_tx = false;
                    self.revision += 1;
                    Err(aborted_err)
                } else {
                    if let Err(commit_err) = self.db.execute_batch("COMMIT") {
                        let _ = self.db.execute_batch("ROLLBACK");
                        self.in_tx = false;
                        self.revision += 1;
                        return Err(Problem::internal(commit_err));
                    }
                    self.in_tx = false;
                    Ok(val)
                }
            }
            Err(err) => {
                let _ = self.db.execute_batch("ROLLBACK");
                self.in_tx = false;
                self.aborted = None;
                self.revision += 1;
                Err(err)
            }
        }
    }

    pub fn decode_entity(id: String, data_str: &str, version: i64) -> Value {
        let mut map = match serde_json::from_str::<Value>(data_str) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        };
        map.insert("id".to_string(), Value::String(id));
        map.insert("version".to_string(), Value::Number(version.into()));
        Value::Object(map)
    }

    pub fn get(&self, kind: &str, id: &str) -> Option<Value> {
        let mut stmt = self
            .db
            .prepare_cached("SELECT data,version FROM entities WHERE kind=? AND id=?")
            .ok()?;
        let row: Option<(String, i64)> = stmt
            .query_row(params![kind, id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .ok()?;
        row.map(|(data, version)| Self::decode_entity(id.to_string(), &data, version))
    }

    pub fn list(&self, kind: &str) -> Vec<Value> {
        let Ok(mut stmt) = self
            .db
            .prepare_cached("SELECT id,data,version FROM entities WHERE kind=? ORDER BY rowid")
        else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(params![kind], |r| {
            let id: String = r.get(0)?;
            let data: String = r.get(1)?;
            let version: i64 = r.get(2)?;
            Ok(Self::decode_entity(id, &data, version))
        }) else {
            return Vec::new();
        };
        rows.flatten().collect()
    }

    /// Memory-friendly SQLite-filtered operation queries so we never load all 5,793 operations at once.
    pub fn list_operations_where(&self, where_sql: &str, sql_params: &[&dyn rusqlite::ToSql]) -> Vec<Value> {
        let query = format!(
            "SELECT id,data,version FROM entities WHERE kind='operation' {where_sql}"
        );
        let Ok(mut stmt) = self.db.prepare(&query) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(sql_params, |r| {
            let id: String = r.get(0)?;
            let data: String = r.get(1)?;
            let version: i64 = r.get(2)?;
            Ok(Self::decode_entity(id, &data, version))
        }) else {
            return Vec::new();
        };
        rows.flatten().collect()
    }

    pub fn put(&mut self, kind: &str, value: Value) -> Result<Value, Problem> {
        self.revision += 1;
        let mut map = match value {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        let id = map
            .shift_remove("id")
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let version = map
            .shift_remove("version")
            .and_then(|v| v.as_i64())
            .unwrap_or(1);
        let data_json = serde_json::to_string(&Value::Object(map)).map_err(Problem::internal)?;
        self.db
            .prepare_cached(
                "INSERT INTO entities VALUES(?,?,?,?) ON CONFLICT(kind,id) DO UPDATE SET data=excluded.data,version=excluded.version",
            )
            .map_err(Problem::internal)?
            .execute(params![kind, id, data_json, version])
            .map_err(Problem::internal)?;
        self.get(kind, &id)
            .ok_or_else(|| Problem::internal("实体写入后读取失败"))
    }

    pub fn setting(&self, key: &str) -> Option<Value> {
        let mut stmt = self
            .db
            .prepare_cached("SELECT data FROM settings WHERE key=?")
            .ok()?;
        let data: Option<String> = stmt
            .query_row(params![key], |r| r.get(0))
            .optional()
            .ok()?;
        data.and_then(|s| serde_json::from_str(&s).ok())
    }

    pub fn set_setting(&mut self, key: &str, value: &Value) -> Result<Value, Problem> {
        self.revision += 1;
        let encoded = serde_json::to_string(value).map_err(Problem::internal)?;
        self.db
            .prepare_cached(
                "INSERT INTO settings VALUES(?,?) ON CONFLICT(key) DO UPDATE SET data=excluded.data",
            )
            .map_err(Problem::internal)?
            .execute(params![key, encoded])
            .map_err(Problem::internal)?;
        Ok(self.setting(key).unwrap_or(Value::Null))
    }

    pub fn ref_get(&self, source: &str, kind: &str, external_id: &str) -> Option<String> {
        let mut stmt = self
            .db
            .prepare_cached("SELECT id FROM refs WHERE source=? AND kind=? AND external_id=?")
            .ok()?;
        stmt.query_row(params![source, kind, external_id], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    pub fn ref_set(&mut self, source: &str, kind: &str, external_id: &str, id: &str) -> Result<String, Problem> {
        self.db
            .prepare_cached(
                "INSERT INTO refs VALUES(?,?,?,?) ON CONFLICT(source,kind,external_id) DO UPDATE SET id=excluded.id",
            )
            .map_err(Problem::internal)?
            .execute(params![source, kind, external_id, id])
            .map_err(Problem::internal)?;
        Ok(id.to_string())
    }

    /// Compatible with Node's `Buffer.concat([nonce(12), authTag(16), ciphertext]).toString("base64")`.
    pub fn secret(&mut self, plaintext: &str, existing_id: Option<&str>) -> Result<String, Problem> {
        let id = existing_id
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let mut nonce_bytes = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut nonce_bytes);
        let cipher = Aes256Gcm::new_from_slice(&self.key).map_err(Problem::internal)?;
        let mut body = plaintext.as_bytes().to_vec();
        let tag = cipher
            .encrypt_in_place_detached(Nonce::from_slice(&nonce_bytes), b"", &mut body)
            .map_err(|_| Problem::internal("AES-256-GCM 加密失败"))?;
        let mut combined = Vec::with_capacity(12 + 16 + body.len());
        combined.extend_from_slice(&nonce_bytes);
        combined.extend_from_slice(tag.as_slice());
        combined.extend_from_slice(&body);
        let encoded = BASE64_STD.encode(&combined);
        let fp = sha256_hex(plaintext.as_bytes());
        self.db
            .prepare_cached(
                "INSERT INTO credentials VALUES(?,?,?) ON CONFLICT(id) DO UPDATE SET value=excluded.value,fingerprint=excluded.fingerprint",
            )
            .map_err(Problem::internal)?
            .execute(params![id, encoded, fp])
            .map_err(Problem::internal)?;
        Ok(id)
    }

    pub fn reveal(&self, id: &str) -> Result<Option<String>, Problem> {
        let mut stmt = self
            .db
            .prepare_cached("SELECT value FROM credentials WHERE id=?")
            .map_err(Problem::internal)?;
        let Some(encoded): Option<String> = stmt
            .query_row(params![id], |r| r.get(0))
            .optional()
            .map_err(Problem::internal)?
        else {
            return Ok(None);
        };
        let raw = BASE64_STD
            .decode(encoded.as_bytes())
            .map_err(|_| Problem::internal("凭据密文 Base64 解码失败"))?;
        if raw.len() < 28 {
            return Err(Problem::internal("凭据密文长度不足"));
        }
        let nonce = Nonce::from_slice(&raw[0..12]);
        let tag = Tag::from_slice(&raw[12..28]);
        let mut body = raw[28..].to_vec();
        let cipher = Aes256Gcm::new_from_slice(&self.key).map_err(Problem::internal)?;
        cipher
            .decrypt_in_place_detached(nonce, b"", &mut body, tag)
            .map_err(|_| Problem::internal("凭据解密失败，请核对配套 master.key"))?;
        let text = String::from_utf8(body).map_err(Problem::internal)?;
        Ok(Some(text))
    }

    pub fn fingerprint_of(&self, credential_id: &str) -> Option<String> {
        let mut stmt = self
            .db
            .prepare_cached("SELECT fingerprint FROM credentials WHERE id=?")
            .ok()?;
        stmt.query_row(params![credential_id], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    pub fn same_fingerprint_ids(&self, credential_id: &str) -> HashSet<String> {
        let Some(fp) = self.fingerprint_of(credential_id) else {
            return [credential_id.to_string()].into_iter().collect();
        };
        let Ok(mut stmt) = self
            .db
            .prepare_cached("SELECT id FROM credentials WHERE fingerprint=?")
        else {
            return [credential_id.to_string()].into_iter().collect();
        };
        let Ok(rows) = stmt.query_map(params![fp], |r| r.get::<_, String>(0)) else {
            return [credential_id.to_string()].into_iter().collect();
        };
        rows.flatten().collect()
    }

    pub fn action(&mut self, target: &str, data: &Value) -> Result<(), Problem> {
        let encoded = serde_json::to_string(data).map_err(Problem::internal)?;
        self.db
            .prepare_cached("INSERT INTO actions VALUES(?,?,?,?)")
            .map_err(Problem::internal)?
            .execute(params![
                Uuid::new_v4().to_string(),
                target,
                now_iso(),
                encoded
            ])
            .map_err(Problem::internal)?;
        Ok(())
    }

    pub fn require(&self, kind: &str, id: &str) -> Result<Value, Problem> {
        self.get(kind, id)
            .ok_or_else(|| Problem::new(404, format!("{kind} 不存在")))
    }

    pub fn update(
        &mut self,
        kind: &str,
        id: &str,
        version: i64,
        changes: &Map<String, Value>,
    ) -> Result<Value, Problem> {
        let old = self.require(kind, id)?;
        let old_ver = old.get("version").and_then(Value::as_i64).unwrap_or(1);
        if old_ver != version {
            return Err(Problem::version_conflict(
                "资料已被修改，请读取最新版本",
                old_ver,
            ));
        }
        let mut merged = old.as_object().cloned().unwrap_or_default();
        let fields: Vec<String> = changes.keys().cloned().collect();
        for (k, v) in changes {
            merged.insert(k.clone(), v.clone());
        }
        merged.insert("id".to_string(), Value::String(id.to_string()));
        merged.insert("version".to_string(), Value::Number((version + 1).into()));
        let next = self.put(kind, Value::Object(merged))?;
        self.action(
            id,
            &json!({
                "kind": kind,
                "fields": fields,
                "result": "saved",
            }),
        )?;
        Ok(next)
    }

    pub fn release_memory(&self) {
        self.db.flush_prepared_statement_cache();
        let _ = self.db.execute_batch("PRAGMA shrink_memory;");
    }
}

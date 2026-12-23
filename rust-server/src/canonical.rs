use chrono::{SecondsFormat, Utc};
use serde_json::{Map, Number, Value};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;

pub fn sha256_hex(input: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input);
    let bytes = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn ms_to_iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn parse_iso_ms(s: &str) -> Option<i64> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp_millis());
    }
    // Fallback for date-only strings like "1970-01-01"
    if let Ok(date) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return date
            .and_hms_opt(0, 0, 0)
            .map(|dt| dt.and_utc().timestamp_millis());
    }
    None
}

pub fn json_num(val: f64) -> Value {
    if !val.is_finite() {
        return Value::Null;
    }
    if val.fract() == 0.0 && val >= -(1i64 << 53) as f64 && val <= (1i64 << 53) as f64 {
        Value::Number(Number::from(val as i64))
    } else {
        Number::from_f64(val)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    }
}

fn as_ecmascript_array_index(key: &str) -> Option<u32> {
    if key.is_empty() || (key.len() > 1 && key.starts_with('0')) {
        return None;
    }
    let parsed: u32 = key.parse().ok()?;
    if parsed == u32::MAX {
        None
    } else {
        Some(parsed)
    }
}

fn char_primary_weight(c: char) -> (u8, u32, u8, u8) {
    // Reproduces ICU root/en-US UCA ordering used by V8 String.prototype.localeCompare:
    // whitespace < punctuation ('_' < '-' < ',' < ';' < ':' < '!' < '?' < '.' < '/' ...)
    // < digits < Latin letters (base lowercase, accent secondary, lowercase before uppercase tertiary)
    // < other scripts / CJK Unified Ideographs by codepoint.
    if c.is_whitespace() {
        return (0, c as u32, 0, 0);
    }
    let punct_rank = match c {
        '_' => Some(1),
        '-' => Some(2),
        ',' => Some(3),
        ';' => Some(4),
        ':' => Some(5),
        '!' => Some(6),
        '?' => Some(7),
        '.' => Some(8),
        '\'' => Some(9),
        '"' => Some(10),
        '(' => Some(11),
        ')' => Some(12),
        '[' => Some(13),
        ']' => Some(14),
        '{' => Some(15),
        '}' => Some(16),
        '@' => Some(17),
        '*' => Some(18),
        '/' => Some(19),
        '\\' => Some(20),
        '&' => Some(21),
        '#' => Some(22),
        '%' => Some(23),
        '`' => Some(24),
        '^' => Some(25),
        '+' => Some(26),
        '<' => Some(27),
        '=' => Some(28),
        '>' => Some(29),
        '|' => Some(30),
        '~' => Some(31),
        '$' => Some(32),
        _ if c.is_ascii_punctuation() => Some(40 + c as u32),
        _ => None,
    };
    if let Some(r) = punct_rank {
        return (1, r, 0, 0);
    }
    if c.is_ascii_digit() {
        return (2, (c as u32) - ('0' as u32), 0, 0);
    }
    if c.is_ascii_alphabetic() {
        let lower = c.to_ascii_lowercase() as u32;
        let case_weight = if c.is_ascii_uppercase() { 1 } else { 0 };
        return (3, lower, 0, case_weight);
    }
    // Common Latin-1 accented letters (e.g. é, è, ê, á, ñ, ü)
    let (base_opt, accent, is_upper) = match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => (Some('a'), (c as u32 - 0xdf) as u8, false),
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' => (Some('a'), (c as u32 - 0xbf) as u8, true),
        'ç' => (Some('c'), 1, false),
        'Ç' => (Some('c'), 1, true),
        'è' | 'é' | 'ê' | 'ë' => (Some('e'), (c as u32 - 0xe7) as u8, false),
        'È' | 'É' | 'Ê' | 'Ë' => (Some('e'), (c as u32 - 0xc7) as u8, true),
        'ì' | 'í' | 'î' | 'ï' => (Some('i'), (c as u32 - 0xeb) as u8, false),
        'Ì' | 'Í' | 'Î' | 'Ï' => (Some('i'), (c as u32 - 0xcb) as u8, true),
        'ñ' => (Some('n'), 1, false),
        'Ñ' => (Some('n'), 1, true),
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' => (Some('o'), (c as u32 - 0xf1) as u8, false),
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' => (Some('o'), (c as u32 - 0xd1) as u8, true),
        'ù' | 'ú' | 'û' | 'ü' => (Some('u'), (c as u32 - 0xf8) as u8, false),
        'Ù' | 'Ú' | 'Û' | 'Ü' => (Some('u'), (c as u32 - 0xd8) as u8, true),
        _ => (None, 0, false),
    };
    if let Some(base) = base_opt {
        return (3, base as u32, accent, u8::from(is_upper));
    }
    (4, c as u32, 0, 0)
}

pub fn locale_cmp(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    let mut secondary = Ordering::Equal;
    let mut tertiary = Ordering::Equal;
    let mut ia = a.chars();
    let mut ib = b.chars();
    loop {
        match (ia.next(), ib.next()) {
            (Some(ca), Some(cb)) => {
                let (ga, pa, sa, ta) = char_primary_weight(ca);
                let (gb, pb, sb, tb) = char_primary_weight(cb);
                match (ga, pa).cmp(&(gb, pb)) {
                    Ordering::Equal => {
                        if secondary == Ordering::Equal && sa != sb {
                            secondary = sa.cmp(&sb);
                        }
                        if tertiary == Ordering::Equal && ta != tb {
                            tertiary = ta.cmp(&tb);
                        }
                    }
                    non_eq => return non_eq,
                }
            }
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (None, None) => break,
        }
    }
    secondary.then(tertiary).then_with(|| a.cmp(b))
}

pub fn locale_numeric_cmp(a: &str, b: &str) -> Ordering {
    let mut ia = a.chars().peekable();
    let mut ib = b.chars().peekable();
    let mut case_tie = Ordering::Equal;
    loop {
        match (ia.peek().copied(), ib.peek().copied()) {
            (None, None) => return case_tie.then_with(|| a.cmp(b)),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ca), Some(cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let mut sa = String::new();
                while let Some(&d) = ia.peek() {
                    if d.is_ascii_digit() {
                        sa.push(d);
                        ia.next();
                    } else {
                        break;
                    }
                }
                let mut sb = String::new();
                while let Some(&d) = ib.peek() {
                    if d.is_ascii_digit() {
                        sb.push(d);
                        ib.next();
                    } else {
                        break;
                    }
                }
                let ta = sa.trim_start_matches('0');
                let tb = sb.trim_start_matches('0');
                match ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb)) {
                    Ordering::Equal => {}
                    non_eq => return non_eq,
                }
            }
            (Some(ca), Some(cb)) => {
                ia.next();
                ib.next();
                let (ga, pa, sa, ta) = char_primary_weight(ca);
                let (gb, pb, sb, tb) = char_primary_weight(cb);
                match (ga, pa).cmp(&(gb, pb)) {
                    Ordering::Equal => {
                        if case_tie == Ordering::Equal {
                            case_tie = sa.cmp(&sb).then_with(|| ta.cmp(&tb));
                        }
                    }
                    non_eq => return non_eq,
                }
            }
        }
    }
}

pub fn sort_value(value: &Value) -> Value {
    match value {
        Value::Array(arr) => Value::Array(arr.iter().map(sort_value).collect()),
        Value::Object(map) => {
            let mut idx_keys: Vec<(u32, &String, &Value)> = Vec::new();
            let mut str_keys: Vec<(&String, &Value)> = Vec::new();
            for (k, v) in map {
                if let Some(idx) = as_ecmascript_array_index(k) {
                    idx_keys.push((idx, k, v));
                } else {
                    str_keys.push((k, v));
                }
            }
            idx_keys.sort_by_key(|(idx, _, _)| *idx);
            str_keys.sort_by(|(a, _), (b, _)| locale_cmp(a, b));
            let mut out = Map::with_capacity(map.len());
            for (_, k, v) in idx_keys {
                out.insert(k.clone(), sort_value(v));
            }
            for (k, v) in str_keys {
                out.insert(k.clone(), sort_value(v));
            }
            Value::Object(out)
        }
        _ => value.clone(),
    }
}

pub fn canonical(value: &Value) -> String {
    serde_json::to_string(&sort_value(value)).unwrap_or_else(|_| "null".to_string())
}

pub fn digest(value: &Value) -> String {
    sha256_hex(canonical(value).as_bytes())
}

pub fn same(a: &Value, b: &Value) -> bool {
    canonical(a) == canonical(b)
}

pub fn deep_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(i, j)| deep_equal(i, j))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, vx)| y.get(k).is_some_and(|vy| deep_equal(vx, vy)))
        }
        _ => false,
    }
}

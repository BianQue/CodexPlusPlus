//! 诊断报告的脱敏。
//!
//! 报告是给用户整段贴进 issue 的，里面的设置不能带任何凭据（#3129：贴出来的报告里有
//! 各家中转的明文 Key 和 ChatGPT 的登录 token）。这里按键名识别 Key / Token / 密码，
//! 内嵌的 `auth.json`、`config.toml` 文本解析后同样处理，解析不了的整段走兜底脱敏。

use serde_json::{Map, Value};

use crate::config_doctor::{mask_secret, redact_secrets};

/// 键名（去掉大小写、下划线和连字符后）里含这些词的，值按凭据处理。
const SECRET_WORDS: &[&str] = &[
    "apikey",
    "token",
    "secret",
    "password",
    "passwd",
    "authorization",
    "cookie",
    "credential",
    "privatekey",
    "accesskey",
];

/// 以这些词结尾的键存的是名字、编号或位置，不是凭据本身（`apiKeyEnv`、`activeApiKeyId`）。
const PLAIN_SUFFIXES: &[&str] = &["env", "envvar", "envkey", "id", "ids", "name", "header", "path", "file"];

/// 这些表里的值不看键名、整体按凭据处理：MCP 的 `env`、各类请求头（键名是用户起的，认不全）。
const SECRET_TABLES: &[&str] = &["env", "headers", "httpheaders", "envhttpheaders"];

/// 当前这一层的值怎么处理。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// 键名看不出是凭据：只去掉一眼能认出的 Key 和网址里的账号密码。
    Plain,
    /// 在一个凭据字段下面（`apiKeys`、`tokens`）：打码，名字、编号这类字段除外。
    Secret,
    /// 在 [`SECRET_TABLES`] 里：全部打码。
    Table,
}

/// 把要放进诊断报告的 JSON 脱敏。结构和非凭据字段原样保留。
pub fn redact_report_value(value: Value) -> Value {
    redact(value, Mode::Plain)
}

/// 脱敏 CLI / 上游报错，不用诊断报告的部分打码（会保留凭据头尾）。
pub(crate) fn redact_message(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let auth_redacted = crate::vision::redact_secrets(text, "");
    let mut rest = auth_redacted.as_str();
    while !rest.is_empty() {
        let start = rest.len() - rest.trim_start_matches(message_delimiter).len();
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        if rest.is_empty() {
            break;
        }
        let end = rest.find(message_delimiter).unwrap_or(rest.len());
        let token = &rest[..end];
        let scheme = token.split_once("://").map(|(scheme, _)| scheme);
        if scheme.is_some_and(|scheme| {
            scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
        }) {
            let safe = crate::gateway::diagnostics::safe_endpoint(token);
            out.push_str(safe.as_deref().unwrap_or("[redacted URL]"));
            rest = &rest[end..];
        } else if is_absolute_diagnostic_path(token) {
            let quote = out
                .chars()
                .next_back()
                .filter(|c| matches!(c, '"' | '\'' | '`'));
            let end = if let Some(quote) = quote {
                rest.find([quote, '\r', '\n']).unwrap_or(rest.len())
            } else {
                // anyhow 用 `: ` 拼接错误链，路径本身可能无引号并含空格。
                let line = rest.split(['\r', '\n']).next().unwrap_or(rest);
                line.find(": ").or_else(|| line.find('：')).unwrap_or(end)
            };
            out.push_str("[redacted path]");
            rest = &rest[end..];
        } else if let Some((start, end)) = secret_assignment(rest, token, out.chars().next_back()) {
            out.push_str(&rest[..start]);
            out.push_str("\"***\"");
            rest = &rest[end..];
        } else if token
            .trim_start_matches('[')
            .starts_with(crate::gateway::store::CLIENT_TOKEN_PREFIX)
        {
            out.push_str("***");
            rest = &rest[end..];
        } else {
            out.push_str(token);
            rest = &rest[end..];
        }
    }
    redact_secrets(&out)
}

fn message_delimiter(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | '`' | '(' | ')' | '<' | '>' | ',' | '{' | '}' | '：'
        )
}

fn is_absolute_diagnostic_path(token: &str) -> bool {
    token.starts_with('/')
        || token.starts_with(r"\\")
        || token.starts_with("file://")
        || matches!(token.as_bytes(), [letter, b':', b'/' | b'\\', ..] if letter.is_ascii_alphabetic())
}

fn secret_assignment(rest: &str, token: &str, previous: Option<char>) -> Option<(usize, usize)> {
    let name_end = token.find([':', '=']).unwrap_or(token.len());
    let name = &token[..name_end];
    if !is_secret_key(&normalized(name)) {
        return None;
    }
    let mut tail = &rest[name_end..];
    if let Some(quote @ ('"' | '\'' | '`')) = previous {
        tail = tail.strip_prefix(quote).unwrap_or(tail);
    }
    let tail = tail.trim_start_matches([' ', '\t']);
    let value = tail
        .strip_prefix([':', '='])?
        .trim_start_matches([' ', '\t']);
    let start = rest.len() - value.len();
    let value_end = match value.chars().next() {
        Some(quote @ ('"' | '\'' | '`')) => quoted_value_end(value, quote),
        _ => value.find(message_delimiter).unwrap_or(value.len()),
    };
    Some((start, start + value_end))
}

fn quoted_value_end(value: &str, quote: char) -> usize {
    let mut escaped = false;
    for (index, ch) in value.char_indices().skip(1) {
        if ch == '\r' || ch == '\n' {
            return index;
        }
        if ch == quote && !escaped {
            return index + 1;
        }
        escaped = ch == '\\' && !escaped;
    }
    value.len()
}

fn redact(value: Value, mode: Mode) -> Value {
    match value {
        Value::String(text) if mode == Mode::Plain => Value::String(redact_plain_text(&text)),
        Value::String(text) => Value::String(mask_secret(&text)),
        Value::Array(items) => Value::Array(items.into_iter().map(|item| redact(item, mode)).collect()),
        Value::Object(object) => Value::Object(redact_object(object, mode)),
        other => other,
    }
}

fn redact_object(object: Map<String, Value>, mode: Mode) -> Map<String, Value> {
    // `{ key, value }` 形状的一行（自定义请求头）：名字留着，值按名字判断。
    if let (Some(Value::String(key)), Some(Value::String(_))) = (object.get("key"), object.get("value")) {
        let value_mode = match mode {
            Mode::Plain if has_secret_word(&normalized(key)) => Mode::Secret,
            mode => mode,
        };
        return object
            .into_iter()
            .map(|(name, value)| {
                let value = if name == "value" { redact(value, value_mode) } else { value };
                (name, value)
            })
            .collect();
    }
    object
        .into_iter()
        .map(|(name, value)| {
            let key = normalized(&name);
            let value = match value {
                Value::String(text) if key.ends_with("contents") => redact_embedded_file(&text),
                value => redact(value, child_mode(mode, &key)),
            };
            (name, value)
        })
        .collect()
}

fn child_mode(parent: Mode, key: &str) -> Mode {
    if parent == Mode::Table || SECRET_TABLES.contains(&key) {
        Mode::Table
    } else if PLAIN_SUFFIXES.iter().any(|suffix| key.ends_with(suffix)) {
        Mode::Plain
    } else if parent == Mode::Secret || has_secret_word(key) {
        Mode::Secret
    } else {
        Mode::Plain
    }
}

fn normalized(key: &str) -> String {
    key.chars()
        .filter(|c| !matches!(c, '_' | '-'))
        .flat_map(char::to_lowercase)
        .collect()
}

fn has_secret_word(key: &str) -> bool {
    SECRET_WORDS.iter().any(|word| key.contains(word))
}

fn is_secret_key(key: &str) -> bool {
    has_secret_word(key) && !PLAIN_SUFFIXES.iter().any(|suffix| key.ends_with(suffix))
}

/// 设置里内嵌的文件正文（`authContents`、`configContents` 等）：解析成结构后按同样的规则脱敏。
fn redact_embedded_file(text: &str) -> Value {
    if text.trim().is_empty() {
        return Value::String(text.to_string());
    }
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        return redact(value, Mode::Plain);
    }
    if let Some(value) = toml::from_str::<toml::Value>(text)
        .ok()
        .and_then(|value| serde_json::to_value(value).ok())
    {
        return redact(value, Mode::Plain);
    }
    Value::String(redact_secrets(text))
}

/// 键名看不出是凭据的字符串：去掉网址里的账号密码和查询串里的 Key，以及一眼能认出的 Key 形状。
fn redact_plain_text(text: &str) -> String {
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("sk-") || lower.starts_with("bearer ") {
        return mask_secret(trimmed);
    }
    let Some((scheme, rest)) = text.split_once("://") else {
        return text.to_string();
    };
    if scheme.is_empty() || !scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-')) {
        return text.to_string();
    }
    let (address, query) = match rest.split_once('?') {
        Some((address, query)) => (address, Some(query)),
        None => (rest, None),
    };
    let authority_end = address.find('/').unwrap_or(address.len());
    let (authority, path) = address.split_at(authority_end);
    let authority = match authority.rsplit_once('@') {
        Some((_, host)) => format!("***@{host}"),
        None => authority.to_string(),
    };
    let mut out = format!("{scheme}://{authority}{path}");
    if let Some(query) = query {
        let (query, fragment) = match query.split_once('#') {
            Some((query, fragment)) => (query, Some(fragment)),
            None => (query, None),
        };
        let pairs: Vec<String> = query
            .split('&')
            .map(|pair| match pair.split_once('=') {
                Some((name, value)) if !value.is_empty() && is_secret_query_name(name) => format!("{name}=***"),
                _ => pair.to_string(),
            })
            .collect();
        out.push('?');
        out.push_str(&pairs.join("&"));
        if let Some(fragment) = fragment {
            out.push('#');
            out.push_str(fragment);
        }
    }
    out
}

fn is_secret_query_name(name: &str) -> bool {
    let key = normalized(name);
    key == "key" || is_secret_key(&key)
}

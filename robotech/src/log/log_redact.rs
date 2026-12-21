//! # 日志脱敏（log_redact）
//!
//! 配置结构体普遍用 `#[derive(Debug)]` 打印到启动日志，而 `NatsConfig`、
//! `RabbitMQConfig`、`WebServerConfig` 这类结构体里带口令、令牌和签名密钥。
//! 直接把 `{:?}` 写进日志，等于把生产密钥落到日志文件里，任何能翻日志的人都能拿到。
//!
//! 本模块提供一个纯字符串处理函数：把已格式化好的 Debug 文本里的敏感字段值
//! 替换成 `***`，其余内容原样保留。放在「格式化之后」处理，好处是不需要给
//! 每个配置结构体实现自定义 `Debug`，也不会因为新增字段而漏掉。

/// 敏感字段名（小写，`_` 与 `-` 等价）。
const SENSITIVE_KEYS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "token",
    "secret",
    "secret_key",
    "secretkey",
    "private_key",
    "privatekey",
    "access_key",
    "accesskey",
    "api_key",
    "apikey",
    "sign_key",
    "encrypt_key",
    "credential",
    "credentials",
];

/// 判断字段名是否为敏感字段。
fn is_sensitive_key(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase().replace('-', "_");
    SENSITIVE_KEYS.iter().any(|it| *it == normalized)
}

/// 标识符字符：字母、数字、下划线与连字符。
///
/// 连字符也算进来，是因为配置结构体按 kebab-case 反序列化后，
/// Debug 输出里的字段名可能是 `secret-key` 这种形态。
fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// 从 `start` 起跳过空白，返回第一个非空白字符的下标。
fn skip_ws(chars: &[char], mut start: usize) -> usize {
    while start < chars.len() && chars[start].is_whitespace() {
        start += 1;
    }
    start
}

/// 判断 `chars[start..]` 是否以 `pat` 开头。
fn starts_with(chars: &[char], start: usize, pat: &str) -> bool {
    let pat: Vec<char> = pat.chars().collect();
    start + pat.len() <= chars.len() && chars[start..start + pat.len()] == pat[..]
}

/// 跳过一段带转义的双引号字符串，返回右引号之后的下标。
fn skip_string(chars: &[char], start: usize) -> usize {
    let mut i = start + 1;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            '"' => return i + 1,
            _ => i += 1,
        }
    }
    chars.len()
}

/// 把 Debug 文本中敏感字段的值替换成 `***`。
///
/// 覆盖 `#[derive(Debug)]` 实际会打出来的几种形态：
/// - `password: "abc"` → `password: "***"`
/// - `password: Some("abc")` → `password: Some("***")`
/// - `token: None` → 原样保留（没有可泄露的内容）
/// - `password: Some(***)` → 原样保留（已脱敏）
///
/// ## 参数
/// * `text` - 已格式化的 Debug 文本
///
/// ## 返回值
/// 脱敏后的字符串；没有命中敏感字段时内容与入参一致。
pub fn redact_debug(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;

    while i < chars.len() {
        // 只在「字段名起点 + 可选空白 + ':'」时才当作字段名，
        // 避免把 `password_note` 之类普通字段名的前缀误判成敏感字段。
        let at_boundary = i == 0 || !is_ident_char(chars[i - 1]);
        if at_boundary && (chars[i].is_ascii_alphabetic() || chars[i] == '_') {
            let key_start = i;
            let mut key_end = i;
            while key_end < chars.len() && is_ident_char(chars[key_end]) {
                key_end += 1;
            }
            let key: String = chars[key_start..key_end].iter().collect();
            let after_ws = skip_ws(&chars, key_end);
            if is_sensitive_key(&key) && after_ws < chars.len() && chars[after_ws] == ':' {
                out.extend(&chars[key_start..=after_ws]);
                i = redact_value(&chars, after_ws + 1, &mut out);
                continue;
            }
            out.extend(&chars[key_start..key_end]);
            i = key_end;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }

    out
}

/// 从 `start`（冒号之后）开始输出脱敏后的值，返回值的结束下标。
fn redact_value(chars: &[char], start: usize, out: &mut String) -> usize {
    let pos = skip_ws(chars, start);
    // 原样保留冒号与值之间的空白，脱敏不该改变日志排版
    out.extend(&chars[start..pos]);

    // `Some( … )`：保留 `Some(`，内部按同样规则处理。
    if starts_with(chars, pos, "Some(") {
        out.push_str("Some(");
        let inner_end = mask_one(chars, pos + 5, out);
        // 补上右括号（若有），游标推进到右括号之后
        let close = skip_ws(chars, inner_end);
        if close < chars.len() && chars[close] == ')' {
            out.push(')');
            return close + 1;
        }
        return inner_end;
    }

    mask_one(chars, pos, out)
}

/// 输出单个值（字符串或裸字面量）的脱敏结果，返回值结束下标。
fn mask_one(chars: &[char], start: usize, out: &mut String) -> usize {
    let pos = skip_ws(chars, start);
    out.extend(&chars[start..pos]);
    if pos >= chars.len() {
        return pos;
    }

    if chars[pos] == '"' {
        let end = skip_string(chars, pos);
        out.push_str("\"***\"");
        return end;
    }

    // 裸字面量：读到 `,`、`}`、`)` 为止
    let mut end = pos;
    while end < chars.len() && !matches!(chars[end], ',' | '}' | ')') {
        end += 1;
    }
    let raw: String = chars[pos..end].iter().collect();
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "None" || trimmed == "***" {
        out.push_str(&raw);
    } else {
        out.push_str("***");
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_password_in_some() {
        let src = r#"NatsConfig { servers: ["nats://nats:4222"], user: Some("ruser"), password: Some("epOUJZYQ"), token: None }"#;
        let out = redact_debug(src);
        assert!(out.contains(r#"password: Some("***")"#), "{out}");
        assert!(!out.contains("epOUJZYQ"), "{out}");
        assert!(out.contains(r#"user: Some("ruser")"#), "{out}");
        assert!(out.contains("token: None"), "{out}");
        assert!(out.contains(r#"servers: ["nats://nats:4222"]"#), "{out}");
    }

    #[test]
    fn masks_plain_and_kebab_keys() {
        let src = r#"Config { secret-key: "abc", api_key: "def", private_key: Some("ghi") }"#;
        let out = redact_debug(src);
        assert!(!out.contains("abc") && !out.contains("def") && !out.contains("ghi"), "{out}");
        assert_eq!(out.matches("***").count(), 3, "{out}");
    }

    #[test]
    fn keeps_benign_and_already_masked() {
        let src = r#"WebServerConfig { port: Some(9035), incognito: None, password: Some(***) }"#;
        let out = redact_debug(src);
        assert!(out.contains("port: Some(9035)"), "{out}");
        assert!(out.contains("incognito: None"), "{out}");
        assert!(out.contains("password: Some(***)"), "{out}");
    }

    #[test]
    fn does_not_touch_similar_names() {
        let src = r#"Cfg { password_note: "keep", tokens: 3 }"#;
        let out = redact_debug(src);
        assert!(out.contains(r#"password_note: "keep""#), "{out}");
        assert!(out.contains("tokens: 3"), "{out}");
    }

    #[test]
    fn masks_bare_literal_value() {
        let src = r#"Cfg { token: abc123, next: 1 }"#;
        let out = redact_debug(src);
        assert!(!out.contains("abc123"), "{out}");
        assert!(out.contains("next: 1"), "{out}");
    }
}

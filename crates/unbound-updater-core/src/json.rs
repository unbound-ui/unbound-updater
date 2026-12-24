//! 零第三方依赖的 RFC 8259 轻量 JSON 解析器与确定性格式化器。
//!
//! 仅供 crate 内部序列化与解析 `update-manifest.json`、`update-channels.json` 与
//! 外部更新器事务清单使用，避免引入额外第三方依赖，同时内置输入体积、单字符串长度、
//! 数组/对象成员数与嵌套深度硬上限，防御恶意远端响应触发内存放大或栈溢出。

use std::collections::BTreeMap;
use std::fmt::Write as _;

/// 单个 JSON 文档允许的最大输入字节数（16 MiB），与清单原文上限对齐。
pub(crate) const MAX_JSON_INPUT_BYTES: usize = 16 * 1024 * 1024;

/// 单个 JSON 字符串（含对象键名与字符串值）解码后的最大字节数（256 KiB）。
pub(crate) const MAX_STRING_BYTES: usize = 256 * 1024;

/// 单个 JSON 数组允许的最大元素数量（65,536 条）。
pub(crate) const MAX_ARRAY_ELEMENTS: usize = 65_536;

/// 单个 JSON 对象允许的最大键值对数量（4,096 项）。
pub(crate) const MAX_OBJECT_MEMBERS: usize = 4_096;

/// JSON 容器最大嵌套深度上限（64 层），防止递归解析触发栈溢出。
pub(crate) const MAX_NESTING_DEPTH: usize = 64;

/// 内部轻量 JSON 值树。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JsonValue {
    Null,
    Bool(bool),
    Uint(u64),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    /// 以稳定字段顺序与 2 空格缩进输出可读 JSON 文本。
    pub(crate) fn to_pretty_string(&self) -> String {
        let mut out = String::new();
        write_pretty(self, 0, &mut out);
        out.push('\n');
        out
    }

    /// 以紧凑格式（无多余空白）输出确定性 JSON，供规范化签名载荷使用。
    pub(crate) fn to_compact_string(&self) -> String {
        let mut out = String::new();
        write_compact(self, &mut out);
        out
    }

    pub(crate) fn as_object_map(&self) -> Result<BTreeMap<String, &JsonValue>, String> {
        let Self::Object(entries) = self else {
            return Err(String::from("expected JSON object"));
        };
        let mut map = BTreeMap::new();
        for (k, v) in entries {
            map.insert(k.clone(), v);
        }
        Ok(map)
    }

    /// 消费当前节点并直接取出对象键值对列表，避免反序列化时重复构造 `BTreeMap` 与克隆键名。
    pub(crate) fn into_object(self) -> Result<Vec<(String, JsonValue)>, String> {
        match self {
            Self::Object(entries) => Ok(entries),
            _ => Err(String::from("expected JSON object")),
        }
    }

    /// 消费当前节点并直接取出字符串所有权，避免额外堆克隆。
    pub(crate) fn into_string(self) -> Result<String, String> {
        match self {
            Self::String(s) => Ok(s),
            _ => Err(String::from("expected JSON string")),
        }
    }

    pub(crate) fn as_str(&self) -> Result<&str, String> {
        match self {
            Self::String(s) => Ok(s.as_str()),
            _ => Err(String::from("expected JSON string")),
        }
    }

    pub(crate) fn as_u64(&self) -> Result<u64, String> {
        match self {
            Self::Uint(n) => Ok(*n),
            _ => Err(String::from("expected non-negative JSON integer")),
        }
    }

    pub(crate) fn as_bool(&self) -> Result<bool, String> {
        match self {
            Self::Bool(b) => Ok(*b),
            _ => Err(String::from("expected JSON boolean")),
        }
    }

    pub(crate) fn as_array(&self) -> Result<&[JsonValue], String> {
        match self {
            Self::Array(items) => Ok(items.as_slice()),
            _ => Err(String::from("expected JSON array")),
        }
    }
}

/// 解析完整 JSON 文本为 [`JsonValue`]，并在解析全流程强制执行安全配额上限。
pub(crate) fn parse_json(input: &str) -> Result<JsonValue, String> {
    if input.len() > MAX_JSON_INPUT_BYTES {
        return Err(format!(
            "JSON input size {} exceeds maximum allowed {MAX_JSON_INPUT_BYTES} bytes",
            input.len()
        ));
    }
    let mut parser = JsonParser {
        input,
        bytes: input.as_bytes(),
        pos: 0,
    };
    parser.skip_ws();
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(format!(
            "unexpected trailing character at byte {}",
            parser.pos
        ));
    }
    Ok(value)
}

struct JsonParser<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, String> {
        if depth > MAX_NESTING_DEPTH {
            return Err(format!(
                "JSON nesting depth exceeds maximum allowed {MAX_NESTING_DEPTH}"
            ));
        }
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(String::from("unexpected end of JSON input"));
        };
        match b {
            b'"' => self.parse_string().map(JsonValue::String),
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b't' => self.expect_literal(b"true", JsonValue::Bool(true)),
            b'f' => self.expect_literal(b"false", JsonValue::Bool(false)),
            b'n' => self.expect_literal(b"null", JsonValue::Null),
            b'0'..=b'9' => self.parse_uint().map(JsonValue::Uint),
            other => Err(format!(
                "unexpected byte 0x{other:02x} at offset {}",
                self.pos
            )),
        }
    }

    fn expect_literal(&mut self, literal: &[u8], value: JsonValue) -> Result<JsonValue, String> {
        if self.bytes[self.pos..].starts_with(literal) {
            self.pos += literal.len();
            Ok(value)
        } else {
            Err(format!("invalid JSON literal at offset {}", self.pos))
        }
    }

    fn parse_uint(&mut self) -> Result<u64, String> {
        let start = self.pos;
        if self.peek() == Some(b'0') {
            self.pos += 1;
            if matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("leading zero in JSON number at offset {start}"));
            }
        } else {
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'.' | b'e' | b'E')) {
            return Err(format!(
                "floating-point number is not supported in manifest at offset {start}"
            ));
        }
        let slice = &self.input[start..self.pos];
        slice
            .parse::<u64>()
            .map_err(|_| format!("integer out of u64 range at offset {start}"))
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err(format!("expected '\"' at offset {}", self.pos));
        }
        self.pos += 1;

        // 快路径：无转义字符时直接按整段切片一次性拷贝，且先校验长度上限避免内存放大。
        let first_run_start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b == b'"' {
                let run_len = self.pos - first_run_start;
                if run_len > MAX_STRING_BYTES {
                    return Err(format!(
                        "JSON string length exceeds maximum allowed {MAX_STRING_BYTES} bytes"
                    ));
                }
                let out = self.input[first_run_start..self.pos].to_owned();
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' || b < 0x20 {
                break;
            }
            self.pos += 1;
        }

        let first_run_len = self.pos - first_run_start;
        if first_run_len > MAX_STRING_BYTES {
            return Err(format!(
                "JSON string length exceeds maximum allowed {MAX_STRING_BYTES} bytes"
            ));
        }
        let mut out = String::with_capacity(first_run_len);
        out.push_str(&self.input[first_run_start..self.pos]);

        while let Some(&b) = self.bytes.get(self.pos) {
            match b {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let Some(&esc) = self.bytes.get(self.pos) else {
                        return Err(String::from("unterminated string escape"));
                    };
                    self.pos += 1;
                    let decoded = match esc {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{0008}',
                        b'f' => '\u{000C}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => self.parse_unicode_escape()?,
                        _ => return Err(format!("invalid escape `\\{}`", esc as char)),
                    };
                    push_checked_char(&mut out, decoded)?;
                }
                0x00..=0x1F => {
                    return Err(format!("unescaped control byte 0x{b:02x} in JSON string"));
                }
                _ => {
                    // `self.input` 已保证是合法 UTF-8，且多字节 UTF-8 均 >= 0x80，
                    // 因此扫描至 ASCII 控制符、`"` 或 `\` 必然落在合法字符边界上。
                    let run_start = self.pos;
                    self.pos += 1;
                    while let Some(&next) = self.bytes.get(self.pos) {
                        if next == b'"' || next == b'\\' || next < 0x20 {
                            break;
                        }
                        self.pos += 1;
                    }
                    let chunk = &self.input[run_start..self.pos];
                    if out.len().saturating_add(chunk.len()) > MAX_STRING_BYTES {
                        return Err(format!(
                            "JSON string length exceeds maximum allowed {MAX_STRING_BYTES} bytes"
                        ));
                    }
                    out.push_str(chunk);
                }
            }
        }
        Err(String::from("unterminated JSON string"))
    }

    fn parse_unicode_escape(&mut self) -> Result<char, String> {
        let code = self.parse_hex4()?;
        if (0xD800..=0xDBFF).contains(&code) {
            if !self.bytes[self.pos..].starts_with(b"\\u") {
                return Err(String::from("unpaired high surrogate in JSON string"));
            }
            self.pos += 2;
            let low = self.parse_hex4()?;
            if !(0xDC00..=0xDFFF).contains(&low) {
                return Err(String::from("invalid low surrogate in JSON string"));
            }
            let combined = 0x10000 + ((u32::from(code) - 0xD800) << 10) + (u32::from(low) - 0xDC00);
            char::from_u32(combined).ok_or_else(|| String::from("invalid unicode scalar"))
        } else {
            char::from_u32(u32::from(code)).ok_or_else(|| String::from("invalid unicode escape"))
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err(String::from("truncated \\uXXXX escape"));
        }
        let slice = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| String::from("invalid UTF-8 in \\uXXXX escape"))?;
        let val = u16::from_str_radix(slice, 16)
            .map_err(|_| format!("invalid hex escape `\\u{slice}`"))?;
        self.pos += 4;
        Ok(val)
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, String> {
        if depth > MAX_NESTING_DEPTH {
            return Err(format!(
                "JSON nesting depth exceeds maximum allowed {MAX_NESTING_DEPTH}"
            ));
        }
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            if items.len() >= MAX_ARRAY_ELEMENTS {
                return Err(format!(
                    "JSON array element count exceeds maximum allowed {MAX_ARRAY_ELEMENTS}"
                ));
            }
            let item = self.parse_value(depth)?;
            items.push(item);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => {
                    return Err(format!(
                        "expected ',' or ']' in array at offset {}",
                        self.pos
                    ));
                }
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, String> {
        if depth > MAX_NESTING_DEPTH {
            return Err(format!(
                "JSON nesting depth exceeds maximum allowed {MAX_NESTING_DEPTH}"
            ));
        }
        self.pos += 1; // '{'
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(entries));
        }
        loop {
            if entries.len() >= MAX_OBJECT_MEMBERS {
                return Err(format!(
                    "JSON object member count exceeds maximum allowed {MAX_OBJECT_MEMBERS}"
                ));
            }
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!(
                    "expected ':' after object key at offset {}",
                    self.pos
                ));
            }
            self.pos += 1;
            let value = self.parse_value(depth)?;
            entries.push((key, value));
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(entries));
                }
                _ => {
                    return Err(format!(
                        "expected ',' or '}}' in object at offset {}",
                        self.pos
                    ));
                }
            }
        }
    }
}

fn push_checked_char(out: &mut String, ch: char) -> Result<(), String> {
    if out.len().saturating_add(ch.len_utf8()) > MAX_STRING_BYTES {
        return Err(format!(
            "JSON string length exceeds maximum allowed {MAX_STRING_BYTES} bytes"
        ));
    }
    out.push(ch);
    Ok(())
}

fn write_escaped_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_pretty(value: &JsonValue, indent: usize, out: &mut String) {
    match value {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsonValue::Uint(n) => {
            let _ = write!(out, "{n}");
        }
        JsonValue::String(s) => write_escaped_string(s, out),
        JsonValue::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for (idx, item) in items.iter().enumerate() {
                push_indent(indent + 2, out);
                write_pretty(item, indent + 2, out);
                if idx + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            push_indent(indent, out);
            out.push(']');
        }
        JsonValue::Object(entries) => {
            if entries.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            for (idx, (k, v)) in entries.iter().enumerate() {
                push_indent(indent + 2, out);
                write_escaped_string(k, out);
                out.push_str(": ");
                write_pretty(v, indent + 2, out);
                if idx + 1 < entries.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            push_indent(indent, out);
            out.push('}');
        }
    }
}

fn write_compact(value: &JsonValue, out: &mut String) {
    match value {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsonValue::Uint(n) => {
            let _ = write!(out, "{n}");
        }
        JsonValue::String(s) => write_escaped_string(s, out),
        JsonValue::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_compact(item, out);
            }
            out.push(']');
        }
        JsonValue::Object(entries) => {
            out.push('{');
            for (idx, (k, v)) in entries.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_escaped_string(k, out);
                out.push(':');
                write_compact(v, out);
            }
            out.push('}');
        }
    }
}

fn push_indent(spaces: usize, out: &mut String) {
    for _ in 0..spaces {
        out.push(' ');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_pretty_and_compact_json_with_escapes() {
        let value = JsonValue::Object(vec![
            (String::from("schema_version"), JsonValue::Uint(1)),
            (
                String::from("text"),
                JsonValue::String(String::from("line1\n\"quoted\"\\slash")),
            ),
            (
                String::from("items"),
                JsonValue::Array(vec![JsonValue::Bool(true), JsonValue::Null]),
            ),
        ]);
        let pretty = value.to_pretty_string();
        let parsed = parse_json(&pretty).expect("parse pretty");
        assert_eq!(parsed, value);

        let compact = value.to_compact_string();
        let parsed_compact = parse_json(&compact).expect("parse compact");
        assert_eq!(parsed_compact, value);
    }

    #[test]
    fn rejects_malformed_json_inputs() {
        assert!(parse_json("").is_err());
        assert!(parse_json("{123: 1}").is_err());
        assert!(parse_json("[1, 2,]").is_err());
        assert!(parse_json("{\"a\": 01}").is_err());
        assert!(parse_json("\"unterminated").is_err());
        assert!(parse_json("\"bad\ncontrol\"").is_err());
    }

    #[test]
    fn rejects_json_input_exceeding_max_bytes() {
        let mut oversized = String::with_capacity(MAX_JSON_INPUT_BYTES + 1);
        oversized.push_str(&" ".repeat(MAX_JSON_INPUT_BYTES - 1));
        oversized.push_str("{}");
        let err = parse_json(&oversized).expect_err("oversized JSON input must fail");
        assert!(err.contains("exceeds maximum allowed"));
    }

    #[test]
    fn enforces_json_string_length_limit() {
        let exact_plain = format!("\"{}\"", "a".repeat(MAX_STRING_BYTES));
        let parsed = parse_json(&exact_plain).expect("exact MAX_STRING_BYTES plain string");
        assert_eq!(parsed.as_str().expect("string").len(), MAX_STRING_BYTES);

        let over_plain = format!("\"{}\"", "a".repeat(MAX_STRING_BYTES + 1));
        let err = parse_json(&over_plain).expect_err("plain string over limit must fail");
        assert!(err.contains("JSON string length exceeds"));

        // 覆盖含转义字符的慢路径：解码后刚好超 1 字节须被拒绝。
        let over_escaped = format!("\"\\n{}\"", "b".repeat(MAX_STRING_BYTES));
        let esc_err = parse_json(&over_escaped).expect_err("escaped string over limit must fail");
        assert!(esc_err.contains("JSON string length exceeds"));

        // 覆盖 Unicode 代理对解析正确性。
        let surrogate = parse_json("\"\\uD83D\\uDE80\"").expect("surrogate pair");
        assert_eq!(surrogate.as_str().expect("rocket"), "\u{1F680}");
    }

    #[test]
    fn enforces_json_array_element_limit() {
        let mut exact = String::with_capacity(MAX_ARRAY_ELEMENTS * 2 + 2);
        exact.push('[');
        for idx in 0..MAX_ARRAY_ELEMENTS {
            if idx > 0 {
                exact.push(',');
            }
            exact.push('0');
        }
        exact.push(']');
        let parsed = parse_json(&exact).expect("exact MAX_ARRAY_ELEMENTS");
        assert_eq!(parsed.as_array().expect("array").len(), MAX_ARRAY_ELEMENTS);

        let mut over = String::with_capacity((MAX_ARRAY_ELEMENTS + 1) * 2 + 2);
        over.push('[');
        for idx in 0..=MAX_ARRAY_ELEMENTS {
            if idx > 0 {
                over.push(',');
            }
            over.push('0');
        }
        over.push(']');
        let err = parse_json(&over).expect_err("array exceeding element limit must fail");
        assert!(err.contains("JSON array element count exceeds"));
    }

    #[test]
    fn enforces_json_object_member_limit() {
        let mut exact = String::with_capacity(MAX_OBJECT_MEMBERS * 10 + 2);
        exact.push('{');
        for idx in 0..MAX_OBJECT_MEMBERS {
            if idx > 0 {
                exact.push(',');
            }
            let _ = write!(exact, "\"k{idx}\":0");
        }
        exact.push('}');
        let parsed = parse_json(&exact).expect("exact MAX_OBJECT_MEMBERS");
        assert_eq!(
            parsed.into_object().expect("object").len(),
            MAX_OBJECT_MEMBERS
        );

        let mut over = String::with_capacity((MAX_OBJECT_MEMBERS + 1) * 10 + 2);
        over.push('{');
        for idx in 0..=MAX_OBJECT_MEMBERS {
            if idx > 0 {
                over.push(',');
            }
            let _ = write!(over, "\"k{idx}\":0");
        }
        over.push('}');
        let err = parse_json(&over).expect_err("object exceeding member limit must fail");
        assert!(err.contains("JSON object member count exceeds"));
    }

    #[test]
    fn enforces_json_nesting_depth_limit() {
        let exact_arrays = format!(
            "{}{}",
            "[".repeat(MAX_NESTING_DEPTH),
            "]".repeat(MAX_NESTING_DEPTH)
        );
        assert!(parse_json(&exact_arrays).is_ok());

        let over_arrays = format!(
            "{}{}",
            "[".repeat(MAX_NESTING_DEPTH + 1),
            "]".repeat(MAX_NESTING_DEPTH + 1)
        );
        let err = parse_json(&over_arrays).expect_err("empty arrays exceeding depth must fail");
        assert!(err.contains("JSON nesting depth exceeds"));

        let mut exact_objs = String::new();
        for _ in 0..MAX_NESTING_DEPTH {
            exact_objs.push_str("{\"a\":");
        }
        exact_objs.push('1');
        for _ in 0..MAX_NESTING_DEPTH {
            exact_objs.push('}');
        }
        assert!(parse_json(&exact_objs).is_ok());

        let mut over_objs = String::new();
        for _ in 0..=MAX_NESTING_DEPTH {
            over_objs.push_str("{\"a\":");
        }
        over_objs.push('1');
        for _ in 0..=MAX_NESTING_DEPTH {
            over_objs.push('}');
        }
        let obj_err = parse_json(&over_objs).expect_err("objects exceeding depth must fail");
        assert!(obj_err.contains("JSON nesting depth exceeds"));
    }
}

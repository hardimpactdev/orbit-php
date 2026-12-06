//! `json_encode()` with PHP's default flags, copied from the plain-Rust spike, so Activity `properties` bytes match Eloquent.

use serde_json::Value;

/// `json_encode($value)` with PHP's default flags: `/` escaped as `\/`, non-ASCII as `\uXXXX` (UTF-16 pairs).
pub fn encode(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, &mut out, false);
    out
}

/// `json_encode(json_decode($json, true))`: what PHP stores after decoding a document into arrays, where an empty object
/// becomes an empty list.
pub fn encode_assoc(value: &Value) -> String {
    fn assoc(value: &Value) -> Value {
        match value {
            Value::Object(map) if map.is_empty() => Value::Array(Vec::new()),
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, item)| (key.clone(), assoc(item)))
                    .collect(),
            ),
            Value::Array(items) => Value::Array(items.iter().map(assoc).collect()),
            scalar => scalar.clone(),
        }
    }
    encode(&assoc(value))
}

/// Preserve struct field order while matching PHP's default wire escapes.
pub fn encode_ordered(value: &impl serde::Serialize) -> Result<String, serde_json::Error> {
    use std::fmt::Write as _;
    let json = serde_json::to_string(value)?;
    let mut result = String::new();
    for character in json.chars() {
        match character {
            '/' => result.push_str("\\/"),
            c if u32::from(c) > 0x7f => {
                for unit in c.encode_utf16(&mut [0u16; 2]) {
                    let _ = write!(result, "\\u{unit:04x}");
                }
            }
            c => result.push(c),
        }
    }
    Ok(result)
}

pub fn encode_preserving_fractions(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, &mut out, true);
    out
}

fn write_fraction(value: f64, out: &mut String) {
    use std::fmt::Write as _;
    if value != 0.0 && !(0.0001..1e17).contains(&value.abs()) {
        let scientific = format!("{value:e}");
        let (mantissa, exponent) = scientific.split_once('e').expect("scientific float");
        out.push_str(mantissa);
        if !mantissa.contains('.') {
            out.push_str(".0");
        }
        out.push('e');
        if !exponent.starts_with('-') {
            out.push('+');
        }
        out.push_str(exponent);
    } else {
        let _ = write!(out, "{value}");
        if value.fract() == 0.0 {
            out.push_str(".0");
        }
    }
}

fn write_json(value: &Value, out: &mut String, preserve_fractions: bool) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if preserve_fractions && (n.is_f64() || n.as_i64().is_none()) {
                write_fraction(n.as_f64().expect("JSON number"), out);
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => write_str(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, v) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(v, out, preserve_fractions);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_str(k, out);
                out.push(':');
                write_json(v, out, preserve_fractions);
            }
            out.push('}');
        }
    }
}

fn write_str(s: &str, out: &mut String) {
    use std::fmt::Write;
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '/' => out.push_str("\\/"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if u32::from(c) < 0x20 || u32::from(c) > 0x7f => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    #[test]
    fn encodes_like_php_defaults() {
        // Expected bytes from PHP 8.5: php -r 'echo json_encode(["u"=>"a/b é 😀\x7f"]);'
        let v = serde_json::json!({"u": "a/b é 😀\u{7f}"});
        assert_eq!(
            super::encode(&v),
            "{\"u\":\"a\\/b \\u00e9 \\ud83d\\ude00\u{7f}\"}"
        );
    }
}

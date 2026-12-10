use agy_protocol::{AgyError, AgyResult};
use serde_json::Value;
use uuid::Uuid;

pub fn new_epoch() -> String {
    let simple = Uuid::new_v4().simple().to_string();
    simple[..8].to_string()
}

pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Returns the largest byte index in `s` whose prefix has at most `max_utf16` UTF-16 code units,
/// never splitting a surrogate pair / UTF-8 scalar value.
pub fn safe_utf16_byte_end(s: &str, max_utf16: usize) -> usize {
    let mut units = 0usize;
    for (byte_idx, ch) in s.char_indices() {
        let ch_units = ch.len_utf16();
        if units + ch_units > max_utf16 {
            return byte_idx;
        }
        units += ch_units;
    }
    s.len()
}

pub fn safe_text_prefix(s: &str, max_utf16: usize) -> &str {
    let end = safe_utf16_byte_end(s, max_utf16);
    &s[..end]
}

/// Matches C# `Trim(string? value, int max)`: `value.Length <= max ? value : value[..max] + "…"`.
pub fn trim_ellipsis(value: &str, max_utf16: usize) -> String {
    let end = safe_utf16_byte_end(value, max_utf16);
    if end == value.len() {
        value.to_string()
    } else {
        let mut out = String::with_capacity(end + '…'.len_utf8());
        out.push_str(&value[..end]);
        out.push('…');
        out
    }
}

/// Slices a UTF-8 string by UTF-16 code-unit start offset and length, returning `None` if out of bounds.
pub fn slice_utf16(s: &str, start_utf16: usize, len_utf16: usize) -> Option<&str> {
    let mut units = 0usize;
    let mut start_byte = None;
    let end_utf16 = start_utf16.saturating_add(len_utf16);
    for (byte_idx, ch) in s.char_indices() {
        if units == start_utf16 && start_byte.is_none() {
            start_byte = Some(byte_idx);
        }
        if units == end_utf16 {
            return start_byte.map(|sb| &s[sb..byte_idx]);
        }
        units += ch.len_utf16();
    }
    if units == start_utf16 && len_utf16 == 0 {
        return Some(&s[s.len()..]);
    }
    if units >= end_utf16 {
        return start_byte.map(|sb| &s[sb..]);
    }
    None
}

pub fn arg_text(args: &Value, key: &str, limit: usize) -> AgyResult<Option<String>> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(text) = val.as_str() else {
        return Err(AgyError::invalid_argument(format!(
            "{key} must be a string."
        )));
    };
    if utf16_len(text) > limit {
        return Err(AgyError::invalid_argument(format!(
            "{key} exceeds its length limit."
        )));
    }
    Ok(Some(text.to_string()))
}

pub fn arg_number(args: &Value, key: &str, fallback: i32, min: i32, max: i32) -> AgyResult<i32> {
    let Some(val) = args.get(key) else {
        return Ok(fallback);
    };
    let Some(num) = val.as_i64() else {
        return Err(AgyError::invalid_argument(format!(
            "{key} is out of range."
        )));
    };
    let Ok(num32) = i32::try_from(num) else {
        return Err(AgyError::invalid_argument(format!(
            "{key} is out of range."
        )));
    };
    if num32 < min || num32 > max {
        return Err(AgyError::invalid_argument(format!(
            "{key} is out of range."
        )));
    }
    Ok(num32)
}

pub fn arg_f64(args: &Value, key: &str, fallback: f64) -> AgyResult<f64> {
    let Some(val) = args.get(key) else {
        return Ok(fallback);
    };
    let Some(num) = val.as_f64() else {
        return Err(AgyError::invalid_argument(format!(
            "{key} must be a finite number."
        )));
    };
    if !num.is_finite() {
        return Err(AgyError::invalid_argument(format!(
            "{key} must be a finite number."
        )));
    }
    Ok(num)
}

pub fn arg_flag(args: &Value, key: &str, fallback: bool) -> AgyResult<bool> {
    let Some(val) = args.get(key) else {
        return Ok(fallback);
    };
    let Some(flag) = val.as_bool() else {
        return Err(AgyError::invalid_argument(format!(
            "{key} must be boolean."
        )));
    };
    Ok(flag)
}

pub fn has_prop(args: &Value, key: &str) -> bool {
    args.as_object().is_some_and(|m| m.contains_key(key))
}

/// Checks if a Windows path is fully qualified (`C:\...`, `C:/...`, or `\\server\share...`),
/// matching .NET `Path.IsPathFullyQualified`.
pub fn is_fully_qualified_windows_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    if bytes.len() >= 2
        && (bytes[0] == b'\\' || bytes[0] == b'/')
        && (bytes[1] == b'\\' || bytes[1] == b'/')
    {
        return true;
    }
    false
}

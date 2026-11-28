//! Мелочи для разбора ответов сервисов.

use serde_json::Value;

/// Экранирование одной части пути или параметра запроса (как `Uri.EscapeDataString`).
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Экранировать каждую часть пути, сохранив `/`.
pub fn esc_path(p: &str) -> String {
    p.split('/').filter(|x| !x.is_empty()).map(esc).collect::<Vec<_>>().join("/")
}

pub fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Поле объекта; ответ бывает обёрнут в `body`.
pub fn unwrap_body(v: Value) -> Value {
    match v {
        Value::Object(mut m) if m.get("body").is_some_and(|b| b.is_object()) => m.remove("body").unwrap(),
        other => other,
    }
}

pub fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

pub fn u64_of(v: &Value, key: &str) -> Option<u64> {
    match v.get(key)? {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().map(|f| f as u64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Счётчик «Читаю список… папок: N, файлов: M».
#[derive(Default)]
pub struct Counter {
    pub dirs: usize,
    pub files: usize,
}

impl Counter {
    pub fn text(&self) -> String {
        format!("Читаю список… папок: {}, файлов: {}", self.dirs, self.files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes() {
        assert_eq!(esc("a b/в"), "a%20b%2F%D0%B2");
        assert_eq!(esc_path("/h8cv/LyJb/Папка 1/"), "h8cv/LyJb/%D0%9F%D0%B0%D0%BF%D0%BA%D0%B0%201");
        assert_eq!(unescape("%D0%9F%D0%B0%D0%BF%D0%BA%D0%B0%201"), "Папка 1");
    }
}

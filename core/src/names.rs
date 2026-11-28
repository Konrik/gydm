//! Имена и пути для Windows: чистка запрещённых символов, CON/NUL, длинные пути,
//! естественная сортировка (2 раньше 10).

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2",
    "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Часть пути, которую примет Windows: `<>:"/\|?*` и управляющие символы → `_`,
/// без точек и пробелов в конце, не CON/NUL и подобные.
pub fn clean_name(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if (c as u32) < 32 => '_',
            c => c,
        })
        .collect();
    s = s.trim().trim_end_matches(['.', ' ']).to_string();
    if s.is_empty() {
        return "_".into();
    }
    let stem = s.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        s.insert(0, '_');
    }
    s
}

/// Путь, который Windows откроет даже длиннее 260 символов (префикс `\\?\`).
pub fn long_path(p: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let s = p.as_os_str().to_string_lossy();
        if s.len() >= 240 && !s.starts_with(r"\\?\") && p.is_absolute() {
            if let Some(rest) = s.strip_prefix(r"\\") {
                return PathBuf::from(format!(r"\\?\UNC\{rest}"));
            }
            return PathBuf::from(format!(r"\\?\{}", s.replace('/', "\\")));
        }
    }
    p.to_path_buf()
}

/// Ключ естественной сортировки, как в скриптах: числа дополняются нулями до 12 знаков.
pub fn natural_key(text: &str) -> String {
    let low = text.to_lowercase();
    let mut out = String::with_capacity(low.len() + 8);
    let mut digits = String::new();
    for ch in low.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else {
            flush_digits(&mut out, &mut digits);
            out.push(ch);
        }
    }
    flush_digits(&mut out, &mut digits);
    out
}

fn flush_digits(out: &mut String, digits: &mut String) {
    if digits.is_empty() {
        return;
    }
    for _ in digits.len()..12 {
        out.push('0');
    }
    out.push_str(digits);
    digits.clear();
}

pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    natural_key(a).cmp(&natural_key(b))
}

/// Число в начале имени папки («  12 Серия» → «12»), для «Чётные / Нечётные».
pub fn leading_number(name: &str) -> Option<&str> {
    let t = name.trim_start();
    let end = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    if end == 0 { None } else { Some(&t[..end]) }
}

/// Маска вида `*.mov` или `A00?_*` (без учёта регистра). Несколько масок — через `;` или `,`.
pub fn mask_matches(mask: &str, name: &str) -> bool {
    mask.split([';', ','])
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .any(|m| wildcard(&m.to_lowercase(), &name.to_lowercase()))
}

fn wildcard(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Расширение файла в нижнем регистре, без точки.
pub fn extension(name: &str) -> Option<String> {
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() || ext.len() > 10 || ext.contains(' ') {
        return None;
    }
    Some(ext.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_names_for_windows() {
        assert_eq!(clean_name("a<b>c:d\"e/f\\g|h?i*j"), "a_b_c_d_e_f_g_h_i_j");
        assert_eq!(clean_name("  папка. . "), "папка");
        assert_eq!(clean_name("..."), "_");
        assert_eq!(clean_name(""), "_");
        assert_eq!(clean_name("CON"), "_CON");
        assert_eq!(clean_name("nul.txt"), "_nul.txt");
        assert_eq!(clean_name("COM10"), "COM10");
        assert_eq!(clean_name("Console"), "Console");
        assert_eq!(clean_name("tab\there"), "tab_here");
    }

    #[test]
    fn natural_order() {
        let mut v = vec!["10.mov", "2.mov", "1.mov", "Б", "а"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["1.mov", "2.mov", "10.mov", "а", "Б"]);
    }

    #[test]
    fn leading_numbers() {
        assert_eq!(leading_number("  12 Серия"), Some("12"));
        assert_eq!(leading_number("Серия 12"), None);
        assert_eq!(leading_number("007"), Some("007"));
    }

    #[test]
    fn masks() {
        assert!(mask_matches("*.mov", "1124.MOV"));
        assert!(mask_matches("A00?_*", "a001_take.mov"));
        assert!(!mask_matches("A00?_*", "A0010_take.mov"));
        assert!(mask_matches("*.txt; *.mov", "x.mov"));
        assert!(!mask_matches("*.txt", "x.mov"));
    }

    #[test]
    fn extensions() {
        assert_eq!(extension("a.MOV").as_deref(), Some("mov"));
        assert_eq!(extension(".bashrc"), None);
        assert_eq!(extension("noext"), None);
    }
}

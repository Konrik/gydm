//! Размеры, скорость и время по-русски — как в скриптах: «15,20 ГБ», «14,9 МБ/с», «11 мин 40 с».

const KB: f64 = 1024.0;
const MB: f64 = KB * 1024.0;
const GB: f64 = MB * 1024.0;

/// Число с запятой и пробелами между тысячами: 1234,5 → «1 234,5».
pub fn number(v: f64, decimals: usize) -> String {
    let s = format!("{v:.decimals$}");
    let (int, frac) = match s.split_once('.') {
        Some((i, f)) => (i.to_string(), Some(f.to_string())),
        None => (s.clone(), None),
    };
    let (sign, digits) = int.strip_prefix('-').map(|d| ("-", d)).unwrap_or(("", int.as_str()));
    let mut grouped = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            grouped.push('\u{a0}');
        }
        grouped.push(ch);
    }
    match frac {
        Some(f) => format!("{sign}{grouped},{f}"),
        None => format!("{sign}{grouped}"),
    }
}

/// Размер: число и единица отдельно — для крупных цифр в шапке.
pub fn size_parts(bytes: u64) -> (String, &'static str) {
    let b = bytes as f64;
    if b >= GB {
        (number(b / GB, 2), "ГБ")
    } else if b >= MB {
        (number(b / MB, 1), "МБ")
    } else {
        (number(b / KB, 0), "КБ")
    }
}

/// Размер в той же единице, что и `like` — для «15,20 / 25,37 ГБ».
pub fn size_in_unit_of(bytes: u64, like: u64) -> String {
    let l = like as f64;
    let b = bytes as f64;
    if l >= GB {
        number(b / GB, 2)
    } else if l >= MB {
        number(b / MB, 1)
    } else {
        number(b / KB, 0)
    }
}

pub fn size(bytes: u64) -> String {
    let (n, u) = size_parts(bytes);
    format!("{n} {u}")
}

pub fn speed(bytes_per_sec: f64) -> String {
    if bytes_per_sec <= 0.0 || !bytes_per_sec.is_finite() {
        return "—".into();
    }
    format!("{}/с", size(bytes_per_sec as u64))
}

/// Время: «2 ч 05 мин», «11 мин 40 с», «24 с»; непонятно сколько — «—».
pub fn duration(sec: f64) -> String {
    if sec <= 0.0 || !sec.is_finite() {
        return "—".into();
    }
    let t = sec.round() as u64;
    let (h, m, s) = (t / 3600, (t / 60) % 60, t % 60);
    if h >= 1 {
        format!("{h} ч {m:02} мин")
    } else if t >= 60 {
        format!("{m} мин {s:02} с")
    } else {
        format!("{s} с")
    }
}

/// «осталось» по скорости; без скорости — «—».
pub fn eta(remaining: u64, speed: f64) -> String {
    if speed <= 0.0 {
        return "—".into();
    }
    duration(remaining as f64 / speed)
}

/// Число файлов со словом: 1 файл, 2 файла, 5 файлов.
pub fn files(n: usize) -> String {
    format!("{n} {}", plural(n, "файл", "файла", "файлов"))
}

pub fn folders(n: usize) -> String {
    format!("{n} {}", plural(n, "папка", "папки", "папок"))
}

pub fn plural<'a>(n: usize, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    let n10 = n % 10;
    let n100 = n % 100;
    if n10 == 1 && n100 != 11 {
        one
    } else if (2..=4).contains(&n10) && !(12..=14).contains(&n100) {
        few
    } else {
        many
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_like_scripts() {
        assert_eq!(size(2 * 1024), "2 КБ");
        assert_eq!(size(341 * 1024 * 1024 + 300 * 1024), "341,3 МБ");
        assert_eq!(size((3.15 * GB) as u64), "3,15 ГБ");
        assert_eq!(size(0), "0 КБ");
        assert_eq!(size((1500.0 * GB) as u64), "1\u{a0}500,00 ГБ");
    }

    #[test]
    fn times_like_scripts() {
        assert_eq!(duration(0.0), "—");
        assert_eq!(duration(24.4), "24 с");
        assert_eq!(duration(700.0), "11 мин 40 с");
        assert_eq!(duration(7500.0), "2 ч 05 мин");
        assert_eq!(eta(100, 0.0), "—");
    }

    #[test]
    fn plurals() {
        assert_eq!(files(1), "1 файл");
        assert_eq!(files(3), "3 файла");
        assert_eq!(files(11), "11 файлов");
        assert_eq!(files(22), "22 файла");
        assert_eq!(files(112), "112 файлов");
    }
}

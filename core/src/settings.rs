//! Настройки в `%APPDATA%\Загрузчик\settings.toml` — файл можно открыть и поправить руками.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::ConflictMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

/// Метаданные для выбора Диска. Секреты хранятся в системной связке ключей.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct YandexAccount {
    pub uid: String,
    pub login: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Папка для скачивания; запоминаем последнюю выбранную.
    pub download_dir: PathBuf,
    /// Создавать подпапку с именем ссылки.
    pub make_subfolder: bool,
    /// Если файл уже есть.
    pub conflict: ConflictMode,
    /// Файлов одновременно в одной загрузке (1–4).
    pub files_at_once: u32,
    /// Ссылок одновременно (1–4).
    pub jobs_at_once: u32,
    /// Потоков (соединений) на один файл, 1–16. Меняется на лету.
    pub threads_per_file: u32,
    /// Ограничение скорости, КБ/с; 0 — нет.
    pub speed_limit_kb: u64,
    /// Продолжать незаконченные загрузки после запуска приложения.
    pub resume_on_start: bool,
    /// Подставлять ссылку из буфера обмена.
    pub use_clipboard: bool,
    /// Уведомление Windows по завершении.
    pub notify: bool,
    /// Не давать компьютеру засыпать, пока идёт скачивание.
    pub prevent_sleep: bool,
    /// Проверять md5/sha256, если сервис их даёт.
    pub verify_hash: bool,
    /// Распаковывать ZIP папки Dropbox после скачивания.
    pub unpack_zip: bool,
    pub theme: Theme,
    /// Прокси: пусто — системный, `none` — без прокси, иначе адрес (`http://host:port`).
    pub proxy: String,
    /// Свои ключи приложений для входа в аккаунты (если не заданы при сборке).
    pub google_client_id: String,
    pub google_client_secret: String,
    pub dropbox_app_key: String,
    pub yandex_client_id: String,
    pub yandex_accounts: Vec<YandexAccount>,
    pub yandex_active: String,
    /// Вид и последний порядок файлов Яндекс Диска.
    pub yandex_grid: bool,
    pub yandex_sort: usize,
    pub yandex_descending: bool,
    /// Проверять обновления при каждом запуске.
    pub update_check: bool,
    /// Скачивать и ставить обновления без вопросов.
    pub update_auto: bool,
    /// Версия, которую пользователь попросил не предлагать.
    pub update_skip: String,
    /// Запускать вместе с Windows.
    pub autostart: bool,
    /// Крестик прячет окно в трей, загрузки идут дальше (выход — из меню значка).
    pub close_to_tray: bool,
    /// Подсказку «GYDM работает в трее» уже показали.
    pub tray_hint_shown: bool,
    /// Ширина боковой панели в точках; узкая (компактная, одни значки) — меньше 150.
    pub sidebar_width: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            download_dir: default_download_dir(),
            make_subfolder: true,
            conflict: ConflictMode::Resume,
            files_at_once: 2,
            jobs_at_once: 1,
            threads_per_file: 4,
            speed_limit_kb: 0,
            resume_on_start: true,
            use_clipboard: true,
            notify: true,
            prevent_sleep: true,
            verify_hash: true,
            unpack_zip: true,
            theme: Theme::System,
            proxy: String::new(),
            google_client_id: String::new(),
            google_client_secret: String::new(),
            dropbox_app_key: String::new(),
            yandex_client_id: String::new(),
            yandex_accounts: Vec::new(),
            yandex_active: String::new(),
            yandex_grid: false,
            yandex_sort: 0,
            yandex_descending: false,
            update_check: true,
            update_auto: false,
            update_skip: String::new(),
            autostart: false,
            close_to_tray: true,
            tray_hint_shown: false,
            sidebar_width: SIDEBAR_MAX,
        }
    }
}

impl Settings {
    pub fn load(path: &Path) -> Settings {
        let mut s: Settings =
            std::fs::read_to_string(path).ok().and_then(|t| toml::from_str(&t).ok()).unwrap_or_default();
        s.files_at_once = s.files_at_once.clamp(1, 4);
        s.jobs_at_once = s.jobs_at_once.clamp(1, 4);
        s.threads_per_file = s.threads_per_file.clamp(1, 16);
        s.sidebar_width = sidebar_width(s.sidebar_width);
        if s.download_dir.as_os_str().is_empty() {
            s.download_dir = default_download_dir();
        }
        s
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)
    }
}

/// Ширина боковой панели: компактная или от наименьшей до обычной.
pub const SIDEBAR_COMPACT: u32 = 64;
pub const SIDEBAR_MIN: u32 = 200;
pub const SIDEBAR_MAX: u32 = 272;

pub fn sidebar_width(w: u32) -> u32 {
    if w < 150 { SIDEBAR_COMPACT } else { w.clamp(SIDEBAR_MIN, SIDEBAR_MAX) }
}

/// В Windows учитывает перенаправление системной папки, в том числе в OneDrive.
pub fn desktop_dir() -> Option<PathBuf> {
    dirs::desktop_dir().filter(|dir| dir.is_absolute())
}

pub fn default_download_dir() -> PathBuf {
    dirs::download_dir().or_else(|| dirs::home_dir().map(|h| h.join("Downloads"))).unwrap_or_else(|| PathBuf::from("."))
}

/// Папка с данными приложения: state.db, settings.toml, logs\.
///
/// Переносимая версия: если рядом с .exe есть папка `data`, всё хранится в ней.
/// Для тестов и отладки — переменная `GYDM_DATA_DIR`.
pub fn data_dir() -> PathBuf {
    if let Ok(d) = std::env::var("GYDM_DATA_DIR")
        && !d.is_empty()
    {
        return PathBuf::from(d);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let portable = dir.join("data");
        if portable.is_dir() {
            return portable;
        }
    }
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("Загрузчик")
}

pub struct Paths {
    pub dir: PathBuf,
    pub db: PathBuf,
    pub settings: PathBuf,
    pub logs: PathBuf,
}

impl Paths {
    pub fn new(dir: PathBuf) -> Self {
        Paths { db: dir.join("state.db"), settings: dir.join("settings.toml"), logs: dir.join("logs"), dir }
    }

    pub fn default_location() -> Self {
        Paths::new(data_dir())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("settings.toml");
        let s = Settings::load(&p);
        assert_eq!(s.files_at_once, 2);
        assert!(s.resume_on_start);
        let mut s2 = s.clone();
        s2.yandex_accounts = vec![
            YandexAccount { uid: "42".into(), login: "alice".into() },
            YandexAccount { uid: "73".into(), login: "bob".into() },
        ];
        s2.yandex_active = "73".into();
        s2.yandex_grid = true;
        s2.yandex_sort = 3;
        s2.yandex_descending = true;
        s2.files_at_once = 9;
        s2.conflict = ConflictMode::Skip;
        s2.save(&p).unwrap();
        let s3 = Settings::load(&p);
        assert_eq!(s3.yandex_accounts, s2.yandex_accounts);
        assert_eq!(s3.yandex_active, "73");
        assert!(s3.yandex_grid && s3.yandex_descending);
        assert_eq!(s3.yandex_sort, 3);
        assert_eq!(s3.files_at_once, 4);
        assert_eq!(s3.conflict, ConflictMode::Skip);
        // неполный файл — остальное по умолчанию
        std::fs::write(&p, "files_at_once = 3\n").unwrap();
        let s4 = Settings::load(&p);
        assert_eq!(s4.files_at_once, 3);
        assert!(s4.make_subfolder);
        assert!(s4.yandex_accounts.is_empty());
    }
}

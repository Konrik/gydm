//! Ошибки движка и сервисов.
//!
//! Главное различие, как в скриптах: ошибка сети (нет связи, DNS, обрыв, таймаут)
//! ждёт сколько угодно, а любая другая считается попыткой и после 10 неудач подряд
//! без новых байтов файл получает статус «Ошибка».

use std::io;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Пользователь нажал «Пауза», «Удалить» или снял галочку.
    #[error("Остановлено")]
    Cancelled,

    /// Нет связи: нет ответа, DNS, обрыв, таймаут. Ждём и повторяем без счёта попыток.
    #[error("{0}")]
    Net(String),

    /// Сервер ответил кодом ошибки.
    #[error("Сервер ответил: {code} {text}")]
    Http { code: u16, text: String },

    /// Ссылка удалена, неправильная или доступ закрыт (400, 403, 404 при открытии).
    #[error("{0}")]
    LinkNotFound(String),

    /// Вместо файла пришла веб-страница: исчерпан лимит скачивания.
    #[error("{0}")]
    Limit(String),

    /// Сервер отдаёт не то, что ожидали (длина, контрольная сумма, непонятный ответ).
    #[error("{0}")]
    Mismatch(String),

    /// Кончилось место на диске — вся загрузка встаёт на паузу.
    #[error("На диске кончилось место")]
    DiskFull,

    /// Нужен вход в аккаунт сервиса.
    #[error("{0}")]
    NeedAccount(String),

    #[error("Ошибка диска: {0}")]
    Io(#[source] io::Error),

    #[error("{0}")]
    Other(String),

    /// Включили загрузку в несколько потоков, пока файл качался одним: перезапустить попытку
    /// с того же места уже по частям.
    #[error("Переключаюсь на загрузку в несколько потоков")]
    Resegment,

    /// Сервер не отдаёт файл частями (на запрос с Range ответил всем файлом).
    #[error("Сервер не даёт качать файл частями")]
    NoRanges,
}

impl Error {
    pub fn other(msg: impl Into<String>) -> Self {
        Error::Other(msg.into())
    }

    /// Ошибка сети, а не ошибка файла или диска?
    pub fn is_net(&self) -> bool {
        matches!(self, Error::Net(_))
    }

    pub fn http_code(&self) -> Option<u16> {
        match self {
            Error::Http { code, .. } => Some(*code),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        if is_disk_full(&e) {
            return Error::DiskFull;
        }
        Error::Io(e)
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        if let Some(status) = e.status() {
            return Error::Http { code: status.as_u16(), text: status.canonical_reason().unwrap_or("").to_string() };
        }
        // обрыв посреди тела (is_body / is_decode) — тоже ошибка сети: ждём и докачиваем
        Error::Net(net_message(&e))
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Mismatch(format!("Непонятный ответ сервера: {e}"))
    }
}

fn is_disk_full(e: &io::Error) -> bool {
    if e.kind() == io::ErrorKind::StorageFull || e.kind() == io::ErrorKind::QuotaExceeded {
        return true;
    }
    // ERROR_DISK_FULL = 112, ERROR_HANDLE_DISK_FULL = 39 (Windows); ENOSPC = 28 (Linux)
    if cfg!(windows) { matches!(e.raw_os_error(), Some(112) | Some(39)) } else { e.raw_os_error() == Some(28) }
}

/// Самое внутреннее (понятное) сообщение об ошибке.
pub fn inner_message(e: &(dyn std::error::Error + 'static)) -> String {
    let mut cur: &(dyn std::error::Error + 'static) = e;
    while let Some(next) = cur.source() {
        cur = next;
    }
    cur.to_string()
}

fn net_message(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        return "сервер не отвечает".into();
    }
    if e.is_connect() {
        let inner = inner_message(e);
        let low = inner.to_lowercase();
        if low.contains("dns") || low.contains("resolve") || low.contains("lookup") || low.contains("no such host") {
            return "не удаётся найти сервер (DNS)".into();
        }
        return format!("нет подключения: {inner}");
    }
    let inner = inner_message(e);
    if inner.is_empty() { "обрыв связи".into() } else { format!("обрыв связи: {inner}") }
}

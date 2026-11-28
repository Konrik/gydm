//! Общие типы: сервисы, ссылки, дерево файлов, состояния.

use serde::{Deserialize, Serialize};

/// Сервис, с которого качаем.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderId {
    Yandex,
    MailRu,
    GDrive,
    Dropbox,
}

impl ProviderId {
    pub const ALL: [ProviderId; 4] = [ProviderId::GDrive, ProviderId::Yandex, ProviderId::Dropbox, ProviderId::MailRu];

    /// Название для интерфейса.
    pub fn title(self) -> &'static str {
        match self {
            ProviderId::Yandex => "Яндекс Диск",
            ProviderId::MailRu => "Облако Mail.ru",
            ProviderId::GDrive => "Google Drive",
            ProviderId::Dropbox => "Dropbox",
        }
    }

    /// Для фраз «Нет связи с …».
    pub fn with_name(self) -> &'static str {
        match self {
            ProviderId::Yandex => "Яндексом",
            ProviderId::MailRu => "Mail.ru",
            ProviderId::GDrive => "Google",
            ProviderId::Dropbox => "Dropbox",
        }
    }

    /// Буква на значке, как в макете.
    pub fn letter(self) -> &'static str {
        match self {
            ProviderId::Yandex => "Я",
            ProviderId::MailRu => "@",
            ProviderId::GDrive => "G",
            ProviderId::Dropbox => "D",
        }
    }

    /// Подсказка, если связи нет дольше минуты.
    pub fn net_hint(self) -> &'static str {
        match self {
            ProviderId::Yandex => " Если так долго — проверь интернет или поменяй DNS на 77.88.8.8.",
            _ => " Если так долго — проверь интернет.",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ProviderId::Yandex => "yandex",
            ProviderId::MailRu => "mailru",
            ProviderId::GDrive => "gdrive",
            ProviderId::Dropbox => "dropbox",
        }
    }

    pub fn from_code(s: &str) -> Option<Self> {
        Some(match s {
            "yandex" => ProviderId::Yandex,
            "mailru" => ProviderId::MailRu,
            "gdrive" => ProviderId::GDrive,
            "dropbox" => ProviderId::Dropbox,
            _ => return None,
        })
    }
}

/// Разобранная ссылка: сервис понял её и знает, что с ней делать.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkRef {
    pub provider: ProviderId,
    /// Ссылка, как её вставил пользователь (без пробелов и кавычек).
    pub url: String,
    /// Ключ ссылки у сервиса (public_key Яндекса, weblink Mail.ru, id Google, ссылка Dropbox).
    pub key: String,
    /// Путь внутри публичной папки, если ссылка ведёт внутрь неё.
    #[serde(default)]
    pub base: String,
    /// Вид ссылки: папка, файл или неизвестно до чтения.
    #[serde(default)]
    pub kind: LinkKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    #[default]
    Unknown,
    File,
    Folder,
}

/// Элемент дерева, который отдаёт сервис.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteNode {
    pub name: String,
    /// Как сервис адресует элемент: путь, weblink или id.
    pub remote: String,
    pub is_dir: bool,
    /// Размер в байтах; None — сервис его не сообщил.
    pub size: Option<u64>,
    pub md5: Option<String>,
    pub sha256: Option<String>,
    pub children: Vec<RemoteNode>,
    /// Почему файл нельзя скачать (например, Google-документ).
    pub skip_reason: Option<String>,
    /// ZIP, который после скачивания можно распаковать (папка Dropbox без аккаунта).
    #[serde(default)]
    pub unpack: bool,
}

impl RemoteNode {
    pub fn file(name: impl Into<String>, remote: impl Into<String>, size: Option<u64>) -> Self {
        RemoteNode { name: name.into(), remote: remote.into(), size, ..Default::default() }
    }

    pub fn dir(name: impl Into<String>, remote: impl Into<String>, children: Vec<RemoteNode>) -> Self {
        RemoteNode { name: name.into(), remote: remote.into(), is_dir: true, children, ..Default::default() }
    }
}

/// Что сервис нашёл по ссылке.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tree {
    /// Имя папки или файла по ссылке.
    pub name: String,
    /// По ссылке один файл: подпапку с именем ссылки не создаём.
    pub single_file: bool,
    pub items: Vec<RemoteNode>,
    /// Предупреждение для окна (например, «папка Dropbox без аккаунта — только ZIP»).
    pub note: Option<String>,
}

/// Файл, для которого нужна прямая ссылка.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFile {
    pub name: String,
    pub remote: String,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HttpMethod {
    #[default]
    Get,
    Post,
}

/// Свежая прямая ссылка на байты файла.
#[derive(Debug, Clone, Default)]
pub struct DirectUrl {
    pub url: String,
    pub method: HttpMethod,
    pub headers: Vec<(String, String)>,
    /// Сервис не поддерживает докачку (например, ZIP папки Dropbox).
    pub no_resume: bool,
}

impl DirectUrl {
    pub fn get(url: impl Into<String>) -> Self {
        DirectUrl { url: url.into(), ..Default::default() }
    }

    pub fn header(mut self, k: &str, v: impl Into<String>) -> Self {
        self.headers.push((k.to_string(), v.into()));
        self
    }
}

/// Состояние загрузки (одной ссылки).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Читаем список файлов по ссылке.
    Reading,
    /// Список получен, пользователь выбирает файлы.
    Picking,
    Queued,
    Running,
    Paused,
    Done,
    Error,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Reading => "reading",
            JobState::Picking => "picking",
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::Paused => "paused",
            JobState::Done => "done",
            JobState::Error => "error",
        }
    }

    pub fn from_code(s: &str) -> Self {
        match s {
            "reading" => JobState::Reading,
            "picking" => JobState::Picking,
            "queued" => JobState::Queued,
            "running" => JobState::Running,
            "paused" => JobState::Paused,
            "done" => JobState::Done,
            _ => JobState::Error,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            JobState::Reading => "Чтение ссылки",
            JobState::Picking => "Выбор файлов",
            JobState::Queued => "В очереди",
            JobState::Running => "Качается",
            JobState::Paused => "Пауза",
            JobState::Done => "Готово",
            JobState::Error => "Ошибка",
        }
    }
}

/// Статус файла внутри загрузки.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Queued,
    Active,
    Done,
    Skipped,
    Failed,
}

impl FileStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            FileStatus::Queued => "queued",
            FileStatus::Active => "active",
            FileStatus::Done => "done",
            FileStatus::Skipped => "skipped",
            FileStatus::Failed => "failed",
        }
    }

    pub fn from_code(s: &str) -> Self {
        match s {
            "active" | "queued" => FileStatus::Queued,
            "done" => FileStatus::Done,
            "skipped" => FileStatus::Skipped,
            "failed" => FileStatus::Failed,
            _ => FileStatus::Queued,
        }
    }

    pub fn is_finished(self) -> bool {
        matches!(self, FileStatus::Done | FileStatus::Skipped)
    }
}

/// Что делать, если файл уже есть в папке.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictMode {
    /// Тот же размер — готово, меньше — докачать, больше — скачать заново.
    #[default]
    Resume,
    /// Есть файл — пропустить (недокачанный .part всё равно докачиваем).
    Skip,
    /// Скачать заново в любом случае.
    Replace,
}

impl ConflictMode {
    pub const ALL: [ConflictMode; 3] = [ConflictMode::Resume, ConflictMode::Skip, ConflictMode::Replace];

    pub fn title(self) -> &'static str {
        match self {
            ConflictMode::Resume => "Докачать",
            ConflictMode::Skip => "Пропустить",
            ConflictMode::Replace => "Заменить",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ConflictMode::Resume => "resume",
            ConflictMode::Skip => "skip",
            ConflictMode::Replace => "replace",
        }
    }

    pub fn from_code(s: &str) -> Self {
        match s {
            "skip" => ConflictMode::Skip,
            "replace" => ConflictMode::Replace,
            _ => ConflictMode::Resume,
        }
    }

    pub fn index(self) -> usize {
        ConflictMode::ALL.iter().position(|m| *m == self).unwrap_or(0)
    }
}

pub type JobId = i64;
pub type NodeId = u32;

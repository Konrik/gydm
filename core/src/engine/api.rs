//! Команды интерфейса движку и события движка интерфейсу.

use std::path::PathBuf;

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::model::{ConflictMode, JobId, JobState, LinkRef, NodeId, ProviderId};
use crate::settings::Settings;
use crate::tree::JobTree;

/// То, что сохраняется о загрузке.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobMeta {
    pub id: JobId,
    pub link: LinkRef,
    /// Имя папки или файла по ссылке.
    pub name: String,
    /// Папка назначения, как её выбрал пользователь.
    pub dest: PathBuf,
    pub make_sub: bool,
    pub conflict: ConflictMode,
    pub state: JobState,
    pub position: i64,
    pub created: DateTime<Local>,
    pub finished: Option<DateTime<Local>>,
    /// Почему загрузка в ошибке или на паузе.
    pub error: Option<String>,
    /// Когда повторить ошибки сами (лимит сервиса).
    pub retry_at: Option<DateTime<Local>>,
    /// Сколько секунд загрузка качалась (без пауз и очереди).
    #[serde(default)]
    pub spent_secs: u64,
}

impl JobMeta {
    /// Папка, куда реально ложатся файлы: назначение + подпапка с именем ссылки.
    pub fn root_dir(&self, single_file: bool) -> PathBuf {
        if self.make_sub && !single_file {
            self.dest.join(crate::names::clean_name(&self.name))
        } else {
            self.dest.clone()
        }
    }
}

/// Как начать загрузку после выбора файлов.
#[derive(Debug, Clone, PartialEq)]
pub struct StartOpts {
    pub dest: PathBuf,
    pub make_sub: bool,
    pub conflict: ConflictMode,
    /// «Скачать» — в начало очереди; «В очередь» — в конец.
    pub now: bool,
    /// Пользователь согласился начать, хотя места мало.
    pub ignore_space: bool,
}

#[derive(Debug, Clone)]
pub enum Command {
    /// Новая загрузка по ссылке. С `start` — сразу в очередь со всеми файлами.
    AddLink {
        url: String,
        start: Option<StartOpts>,
    },
    /// Ресурс из личного кабинета. Не разбираем его как публичную ссылку.
    AddResource {
        link: LinkRef,
        start: StartOpts,
    },
    /// Начать загрузку, для которой выбраны файлы.
    Start {
        job: JobId,
        opts: StartOpts,
    },
    Pause {
        job: JobId,
    },
    Resume {
        job: JobId,
    },
    /// Удалить загрузку; `with_files` — вместе со скачанными файлами.
    Cancel {
        job: JobId,
        with_files: bool,
    },
    /// Какие файлы отмечены. Можно менять прямо во время скачивания.
    SetSelection {
        job: JobId,
        selected: Vec<NodeId>,
    },
    /// Повторить файл с ошибкой (или все ошибки загрузки).
    Retry {
        job: JobId,
        node: Option<NodeId>,
    },
    /// Перетаскивание в очереди: поставить на место `to` (0 — первая).
    Move {
        job: JobId,
        to: usize,
    },
    /// «Начать сейчас» — в начало очереди.
    StartNow {
        job: JobId,
    },
    /// Обновить список с сервера.
    Refresh {
        job: JobId,
    },
    /// Прислать полное дерево загрузки (интерфейс открыл её).
    GetTree {
        job: JobId,
    },
    /// Убрать готовые загрузки из списка «Готово».
    ClearDone,
    SetSettings(Box<Settings>),
    Shutdown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JobSummary {
    pub id: JobId,
    pub provider: ProviderId,
    pub name: String,
    pub url: String,
    pub state: JobState,
    pub position: i64,
    /// Папка, куда ложатся файлы.
    pub dir: PathBuf,
    pub dest: PathBuf,
    pub make_sub: bool,
    pub conflict: ConflictMode,
    pub single_file: bool,
    pub total: u64,
    pub done: u64,
    pub files: usize,
    pub files_done: usize,
    pub files_failed: usize,
    pub files_active: usize,
    pub all_files: usize,
    pub dirs: usize,
    pub speed: f64,
    pub error: Option<String>,
    pub status: Option<String>,
    pub note: Option<String>,
    pub created: DateTime<Local>,
    pub finished: Option<DateTime<Local>>,
    pub retry_at: Option<DateTime<Local>>,
    /// Сколько секунд загрузка качалась.
    pub spent_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Info => "info",
            LogLevel::Warn => "warn",
            LogLevel::Error => "error",
        }
    }

    pub fn from_code(s: &str) -> Self {
        match s {
            "warn" => LogLevel::Warn,
            "error" => LogLevel::Error,
            _ => LogLevel::Info,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LogEntry {
    pub job: Option<JobId>,
    pub time: DateTime<Local>,
    pub level: LogLevel,
    pub text: String,
}

/// Изменение одного файла.
#[derive(Debug, Clone, PartialEq)]
pub struct FileUpdate {
    pub node: NodeId,
    pub status: crate::model::FileStatus,
    pub selected: bool,
    pub done: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum Event {
    /// Загрузка появилась или изменилась (состояние, итоги, строка статуса).
    Job(JobSummary),
    JobRemoved(JobId),
    /// Очистка принадлежащих задаче файлов завершена.
    FilesRemoved(JobId),
    /// Порядок очереди.
    Order(Vec<JobId>),
    /// Полное дерево загрузки.
    TreeReady {
        job: JobId,
        tree: Box<JobTree>,
    },
    /// Файлы поменяли статус или галочку.
    Files {
        job: JobId,
        files: Vec<FileUpdate>,
    },
    /// Каждые 0,4 с для идущих загрузок.
    Progress {
        job: JobId,
        done: u64,
        total: u64,
        speed: f64,
        active: Vec<(NodeId, u64)>,
    },
    /// Общая скорость всех загрузок.
    Speed(f64),
    Log(LogEntry),
    /// Места мало: спросить «Всё равно начать?».
    LowSpace {
        job: JobId,
        free: u64,
        need: u64,
        opts: StartOpts,
    },
    /// Ссылку не понял ни один сервис.
    BadLink {
        url: String,
    },
    /// Загрузка закончилась — для уведомления.
    Finished {
        job: JobId,
        name: String,
        ok: bool,
        failed: usize,
        dir: PathBuf,
    },
    /// Загрузки, восстановленные после запуска, прочитаны.
    Restored {
        jobs: usize,
    },
}

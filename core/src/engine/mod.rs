//! Движок: очередь загрузок, файлы, прогресс. Интерфейс только отправляет команды и
//! рисует события, поэтому его можно заменить, не трогая движок.

pub mod api;
pub mod download;
pub mod limiter;
pub mod segments;
pub mod unzip;
pub mod worker;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Local;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_util::sync::CancellationToken;

use crate::error::Error;
use crate::fmt;
use crate::model::{ConflictMode, FileStatus, JobId, JobState, LinkKind, NodeId, ProviderId, RemoteFile, Tree};
use crate::provider::{AuthSource, Ctx, Provider, detect};
use crate::settings::Settings;
use crate::store::Store;
use crate::system::{SleepGuard, free_space};
use crate::tree::{JobTree, OwnedFile};

pub use api::*;
use download::{Outcome, Shared, Target, bytes_on_disk, part_path};
use segments::map_path;
use worker::{WorkerCtx, WorkerResult};

/// Тайминги; в тестах их уменьшают.
#[derive(Debug, Clone)]
pub struct Timing {
    /// Пауза между повторами — 10 с.
    pub retry_delay: Duration,
    /// Таймаут на ответ и каждое чтение — 60 с.
    pub timeout: Duration,
    /// Пересчёт скорости — 0,4 с.
    pub tick: Duration,
    /// Неудач подряд без новых байтов до статуса «Ошибка» — 10.
    pub fail_limit: u32,
    /// Через сколько повторить файлы, упёршиеся в лимит сервиса.
    pub limit_retry: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            retry_delay: Duration::from_secs(10),
            timeout: Duration::from_secs(60),
            tick: Duration::from_millis(400),
            fail_limit: 10,
            limit_retry: Duration::from_secs(3600),
        }
    }
}

pub struct EngineBuilder {
    providers: Vec<Arc<dyn Provider>>,
    store: Option<Store>,
    settings: Settings,
    timing: Timing,
    auth: Option<Arc<dyn AuthSource>>,
    http: Option<reqwest::Client>,
}

impl EngineBuilder {
    pub fn new(providers: Vec<Arc<dyn Provider>>) -> Self {
        EngineBuilder {
            providers,
            store: None,
            settings: Settings::default(),
            timing: Timing::default(),
            auth: None,
            http: None,
        }
    }

    pub fn store(mut self, s: Store) -> Self {
        self.store = Some(s);
        self
    }

    pub fn settings(mut self, s: Settings) -> Self {
        self.settings = s;
        self
    }

    pub fn timing(mut self, t: Timing) -> Self {
        self.timing = t;
        self
    }

    pub fn auth(mut self, a: Arc<dyn AuthSource>) -> Self {
        self.auth = Some(a);
        self
    }

    pub fn http(mut self, c: reqwest::Client) -> Self {
        self.http = Some(c);
        self
    }

    /// Запустить движок в текущем рантайме tokio.
    pub fn spawn(self) -> (EngineHandle, UnboundedReceiver<Event>, tokio::task::JoinHandle<()>) {
        let (tx_cmd, rx_cmd) = unbounded_channel();
        let (tx_ev, rx_ev) = unbounded_channel();
        let (tx_int, rx_int) = unbounded_channel();
        let http = self.http.unwrap_or_else(|| crate::http::client(&self.settings));
        let shared = Arc::new(Shared::default());
        shared.limiter.set_rate(self.settings.speed_limit_kb * 1024);
        shared.set_threads(self.settings.threads_per_file);
        let engine = Engine {
            providers: self.providers,
            http,
            store: self.store,
            settings: self.settings,
            timing: self.timing,
            auth: self.auth,
            jobs: Vec::new(),
            deleting: Vec::new(),
            removing: HashMap::new(),
            shared,
            tx_ev,
            tx_int,
            sleep: SleepGuard::new(),
            ticks: 0,
            last_tick: Instant::now(),
        };
        let h = tokio::spawn(engine.run(rx_cmd, rx_int));
        (EngineHandle { tx: tx_cmd }, rx_ev, h)
    }
}

#[derive(Clone)]
pub struct EngineHandle {
    tx: UnboundedSender<Command>,
}

impl EngineHandle {
    pub fn send(&self, c: Command) {
        let _ = self.tx.send(c);
    }
}

enum Internal {
    Listed { job: JobId, result: Result<Tree, Error>, refresh: Option<JobState> },
    Status { job: JobId, text: String },
    Log { job: JobId, level: LogLevel, text: String },
    FileDone { job: JobId, node: NodeId, result: WorkerResult, owned: Vec<OwnedFile> },
    Unpacking { job: JobId, node: NodeId, owned: Vec<OwnedFile> },
    Deleted { job: JobId },
}

struct Worker {
    cancel: CancellationToken,
    progress: Arc<AtomicU64>,
    started: Instant,
    path: PathBuf,
}

struct Job {
    meta: JobMeta,
    tree: Option<JobTree>,
    cancel: CancellationToken,
    workers: HashMap<NodeId, Worker>,
    received: Arc<AtomicU64>,
    last_received: u64,
    speed: f64,
    status: Option<String>,
    net_since: Arc<Mutex<Option<Instant>>>,
    start_after_listing: Option<StartOpts>,
    delete_files: bool,
    pending_refresh: Option<JobState>,
    /// Время скачивания с долями секунды.
    spent: f64,
}

impl Job {
    fn new(meta: JobMeta, tree: Option<JobTree>) -> Self {
        Job {
            spent: meta.spent_secs as f64,
            meta,
            tree,
            cancel: CancellationToken::new(),
            workers: HashMap::new(),
            received: Arc::new(AtomicU64::new(0)),
            last_received: 0,
            speed: 0.0,
            status: None,
            net_since: Arc::new(Mutex::new(None)),
            start_after_listing: None,
            delete_files: false,
            pending_refresh: None,
        }
    }

    /// После обновления списка ждём подтверждения пользователя, даже при автозапуске.
    /// В очередях до 0.2.4 это сочетание могло сохраниться в базе как «Готово».
    fn reopen_if_queued(&mut self) {
        if self.meta.state == JobState::Done && self.tree.as_ref().and_then(JobTree::next_queued).is_some() {
            self.meta.state = JobState::Paused;
            self.meta.finished = None;
        }
    }

    fn single_file(&self) -> bool {
        self.tree.as_ref().is_some_and(|t| t.single_file)
    }

    fn root_dir(&self) -> PathBuf {
        self.meta.root_dir(self.single_file())
    }

    /// Остановить всех, кто качает, и завести новый «рубильник».
    fn stop_workers(&mut self) {
        self.cancel.cancel();
        self.cancel = CancellationToken::new();
    }

    fn summary(&self) -> JobSummary {
        let mut s = JobSummary {
            id: self.meta.id,
            provider: self.meta.link.provider,
            name: self.meta.name.clone(),
            url: self.meta.link.url.clone(),
            state: self.meta.state,
            position: self.meta.position,
            dir: self.root_dir(),
            dest: self.meta.dest.clone(),
            make_sub: self.meta.make_sub,
            conflict: self.meta.conflict,
            single_file: self.single_file(),
            total: 0,
            done: 0,
            files: 0,
            files_done: 0,
            files_failed: 0,
            files_active: self.workers.len(),
            all_files: 0,
            dirs: 0,
            speed: if self.meta.state == JobState::Running { self.speed } else { 0.0 },
            error: self.meta.error.clone(),
            status: self.status.clone(),
            note: self.tree.as_ref().and_then(|t| t.note.clone()),
            created: self.meta.created,
            finished: self.meta.finished,
            retry_at: self.meta.retry_at,
            spent_secs: self.meta.spent_secs,
        };
        if let Some(t) = &self.tree {
            let tot = t.totals();
            s.total = tot.bytes;
            s.files = tot.files;
            s.files_done = tot.done_files;
            s.files_failed = tot.failed;
            s.all_files = tot.all_files;
            s.dirs = tot.dirs;
            s.done = self.done_bytes();
        }
        s
    }

    /// Скачано байт: готовые файлы целиком, недокачанные — сколько есть.
    fn done_bytes(&self) -> u64 {
        let Some(t) = &self.tree else { return 0 };
        let mut sum = 0u64;
        for n in t.files() {
            if !n.selected || n.skip_reason.is_some() {
                continue;
            }
            if n.status.is_finished() {
                sum += n.size.unwrap_or(n.done);
            } else if let Some(w) = self.workers.get(&n.id) {
                sum += w.progress.load(Ordering::Relaxed);
            } else {
                sum += n.done.min(n.size.unwrap_or(u64::MAX));
            }
        }
        sum
    }
}

struct Engine {
    providers: Vec<Arc<dyn Provider>>,
    http: reqwest::Client,
    store: Option<Store>,
    settings: Settings,
    timing: Timing,
    auth: Option<Arc<dyn AuthSource>>,
    jobs: Vec<Job>,
    /// Удалённые загрузки, чьи файлы ещё дописываются: удаляем, когда все остановятся.
    deleting: Vec<Job>,
    removing: HashMap<JobId, HashSet<PathBuf>>,
    shared: Arc<Shared>,
    tx_ev: UnboundedSender<Event>,
    tx_int: UnboundedSender<Internal>,
    sleep: SleepGuard,
    ticks: u64,
    last_tick: Instant,
}

impl Engine {
    async fn run(mut self, mut rx_cmd: UnboundedReceiver<Command>, mut rx_int: UnboundedReceiver<Internal>) {
        self.restore();
        self.schedule();
        let mut tick = tokio::time::interval(self.timing.tick);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                c = rx_cmd.recv() => match c {
                    None | Some(Command::Shutdown) => break,
                    Some(c) => self.command(c),
                },
                Some(m) = rx_int.recv() => self.internal(m),
                _ = tick.tick() => self.tick(),
            }
            self.schedule();
        }
        self.shutdown(&mut rx_int).await;
    }

    /// Закрытие окна: останавливаем файлы, но состояние оставляем — после запуска продолжим.
    async fn shutdown(&mut self, rx_int: &mut UnboundedReceiver<Internal>) {
        for j in &mut self.jobs {
            j.cancel.cancel();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while (self.jobs.iter().any(|j| !j.workers.is_empty())
            || !self.deleting.is_empty()
            || !self.removing.is_empty())
            && Instant::now() < deadline
        {
            match tokio::time::timeout(Duration::from_millis(200), rx_int.recv()).await {
                Ok(Some(Internal::FileDone { job, node, result, owned })) => {
                    let keep = self.jobs.iter().find(|j| j.meta.id == job).map(|j| j.meta.state);
                    self.file_done(job, node, result, owned);
                    // состояние «Качается» сохраняем, чтобы после запуска продолжить
                    if let (Some(state), Some(j)) = (keep, self.jobs.iter_mut().find(|j| j.meta.id == job)) {
                        j.meta.state = state;
                    }
                }
                Ok(Some(m @ (Internal::Unpacking { .. } | Internal::Deleted { .. }))) => self.internal(m),
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {}
            }
        }
        for j in &self.jobs {
            self.save_meta(&j.meta);
        }
        self.sleep.set(false);
    }

    fn emit(&self, e: Event) {
        let _ = self.tx_ev.send(e);
    }

    fn idx(&self, id: JobId) -> Option<usize> {
        self.jobs.iter().position(|j| j.meta.id == id)
    }

    fn provider(&self, id: ProviderId) -> Option<Arc<dyn Provider>> {
        self.providers.iter().find(|p| p.id() == id).cloned()
    }

    fn save_meta(&self, m: &JobMeta) {
        if let Some(s) = &self.store
            && let Err(e) = s.update_job(m)
        {
            tracing::warn!("не сохранилась загрузка: {e}");
        }
    }

    fn save_nodes(&self, job: JobId, tree: &JobTree, ids: &[NodeId]) {
        if let Some(s) = &self.store
            && let Err(e) = s.update_nodes(job, ids.iter().filter_map(|id| tree.get(*id)))
        {
            tracing::warn!("не сохранились файлы: {e}");
        }
    }

    fn log(&self, job: Option<JobId>, level: LogLevel, text: impl Into<String>) {
        let e = LogEntry { job, time: Local::now(), level, text: text.into() };
        match level {
            LogLevel::Info => tracing::info!(job, "{}", e.text),
            LogLevel::Warn => tracing::warn!(job, "{}", e.text),
            LogLevel::Error => tracing::error!(job, "{}", e.text),
        }
        if let Some(s) = &self.store {
            let _ = s.add_log(&e);
        }
        self.emit(Event::Log(e));
    }

    fn emit_job(&self, i: usize) {
        self.emit(Event::Job(self.jobs[i].summary()));
    }

    fn emit_order(&self) {
        self.emit(Event::Order(self.jobs.iter().map(|j| j.meta.id).collect()));
    }

    fn emit_files(&self, i: usize, ids: &[NodeId]) {
        let j = &self.jobs[i];
        let Some(t) = &j.tree else { return };
        let files = ids
            .iter()
            .filter_map(|id| t.get(*id))
            .map(|n| FileUpdate {
                node: n.id,
                status: n.status,
                selected: n.selected,
                done: j.workers.get(&n.id).map(|w| w.progress.load(Ordering::Relaxed)).unwrap_or(n.done),
                error: n.error.clone(),
            })
            .collect();
        self.emit(Event::Files { job: j.meta.id, files });
    }

    fn renumber(&mut self) {
        for (i, j) in self.jobs.iter_mut().enumerate() {
            j.meta.position = i as i64;
        }
        if let Some(s) = &self.store {
            let order: Vec<_> = self.jobs.iter().map(|j| (j.meta.id, j.meta.position)).collect();
            let _ = s.set_positions(&order);
        }
        self.emit_order();
    }

    // ---------------- восстановление ----------------

    fn restore(&mut self) {
        let Some(store) = &self.store else { return };
        let loaded = match store.load_jobs() {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("не прочиталась база: {e}");
                return;
            }
        };
        let n = loaded.len();
        for (mut meta, tree) in loaded {
            let mut relist = false;
            match meta.state {
                JobState::Running | JobState::Queued => {
                    meta.state = if self.settings.resume_on_start { JobState::Queued } else { JobState::Paused };
                }
                JobState::Reading => relist = true,
                _ => {}
            }
            if tree.is_none() && !matches!(meta.state, JobState::Error) {
                relist = true;
            }
            let mut job = Job::new(meta, tree);
            job.reopen_if_queued();
            if let Some(t) = &mut job.tree {
                let root = job.meta.root_dir(t.single_file);
                // байты на диске — по факту
                for i in 0..t.nodes.len() {
                    let id = i as NodeId;
                    if t.nodes[i].is_file() && !t.nodes[i].status.is_finished() {
                        let p = t.local_path(&root, id);
                        t.nodes[i].done = bytes_on_disk(&p, t.nodes[i].size);
                    }
                }
            }
            self.jobs.push(job);
            if relist {
                let i = self.jobs.len() - 1;
                let prev = self.jobs[i].meta.state;
                self.jobs[i].meta.state = JobState::Reading;
                let refresh = if self.jobs[i].tree.is_some() { Some(prev) } else { None };
                self.start_listing(i, refresh);
            }
        }
        for i in 0..self.jobs.len() {
            self.save_meta(&self.jobs[i].meta);
            self.emit_job(i);
        }
        self.renumber();
        let unfinished = self.jobs.iter().filter(|j| matches!(j.meta.state, JobState::Queued)).count();
        if unfinished > 0 {
            self.log(None, LogLevel::Info, format!("Продолжаю незаконченные загрузки: {unfinished}"));
        }
        self.emit(Event::Restored { jobs: n });
    }

    // ---------------- команды ----------------

    fn command(&mut self, c: Command) {
        match c {
            Command::AddLink { url, start } => self.add_link(url, start),
            Command::AddResource { link, start } => self.add_resource(link, Some(start)),
            Command::Start { job, opts } => self.start(job, opts),
            Command::Pause { job } => self.pause(job, None),
            Command::Resume { job } => self.resume(job),
            Command::Cancel { job, with_files } => self.cancel(job, with_files),
            Command::SetSelection { job, selected } => self.set_selection(job, selected),
            Command::Retry { job, node } => self.retry(job, node),
            Command::Move { job, to } => self.move_job(job, to),
            Command::StartNow { job } => {
                self.move_job(job, 0);
                if let Some(i) = self.idx(job)
                    && matches!(self.jobs[i].meta.state, JobState::Paused | JobState::Error)
                {
                    self.resume(job);
                }
            }
            Command::Refresh { job } => self.refresh(job),
            Command::GetTree { job } => {
                if let Some(i) = self.idx(job)
                    && let Some(t) = &self.jobs[i].tree
                {
                    let mut t = t.clone();
                    for (id, w) in &self.jobs[i].workers {
                        if let Some(n) = t.get_mut(*id) {
                            n.done = w.progress.load(Ordering::Relaxed);
                        }
                    }
                    self.emit(Event::TreeReady { job, tree: Box::new(t) });
                    if let Some(s) = &self.store
                        && let Ok(entries) = s.load_log(job, 500)
                    {
                        for e in entries {
                            self.emit(Event::Log(e));
                        }
                    }
                }
            }
            Command::ClearDone => {
                let done: Vec<JobId> =
                    self.jobs.iter().filter(|j| j.meta.state == JobState::Done).map(|j| j.meta.id).collect();
                for id in done {
                    self.cancel(id, false);
                }
            }
            Command::SetSettings(s) => {
                if s.proxy != self.settings.proxy {
                    self.http = crate::http::client(&s);
                }
                self.shared.limiter.set_rate(s.speed_limit_kb * 1024);
                self.shared.set_threads(s.threads_per_file);
                self.settings = *s;
            }
            Command::Shutdown => {}
        }
    }

    fn add_link(&mut self, url: String, start: Option<StartOpts>) {
        let Some(link) = detect(&self.providers, &url) else {
            self.emit(Event::BadLink { url });
            return;
        };
        self.add_resource(link, start);
    }

    fn add_resource(&mut self, link: crate::LinkRef, start: Option<StartOpts>) {
        let name = guess_name(&link.url);
        let mut meta = JobMeta {
            id: 0,
            link,
            name,
            dest: self.settings.download_dir.clone(),
            make_sub: self.settings.make_subfolder,
            conflict: self.settings.conflict,
            state: JobState::Reading,
            position: self.jobs.len() as i64,
            created: Local::now(),
            finished: None,
            error: None,
            retry_at: None,
            spent_secs: 0,
        };
        if let Some(o) = &start {
            meta.dest = o.dest.clone();
            meta.make_sub = o.make_sub;
            meta.conflict = o.conflict;
        }
        meta.id = match &self.store {
            Some(s) => s.insert_job(&meta).unwrap_or_else(|e| {
                tracing::warn!("загрузка не записалась в базу: {e}");
                next_temp_id(&self.jobs)
            }),
            None => next_temp_id(&self.jobs),
        };
        let mut job = Job::new(meta, None);
        job.start_after_listing = start;
        job.status = Some("Открываю ссылку…".into());
        self.jobs.push(job);
        let i = self.jobs.len() - 1;
        self.emit_job(i);
        self.emit_order();
        self.start_listing(i, None);
    }

    fn make_ctx(&self, job: JobId, provider: ProviderId, cancel: CancellationToken) -> Ctx {
        let tx = self.tx_int.clone();
        Ctx {
            http: self.http.clone(),
            cancel,
            status: Arc::new(move |text| {
                let _ = tx.send(Internal::Status { job, text });
            }),
            retry_delay: self.timing.retry_delay,
            timeout: self.timing.timeout,
            auth: self.auth.clone(),
            provider: Some(provider),
        }
    }

    fn start_listing(&mut self, i: usize, refresh: Option<JobState>) {
        let job = &self.jobs[i];
        let id = job.meta.id;
        let link = job.meta.link.clone();
        let Some(p) = self.provider(link.provider) else { return };
        let ctx = self.make_ctx(id, link.provider, job.cancel.child_token());
        let tx = self.tx_int.clone();
        tokio::spawn(async move {
            let result = p.list(&ctx, &link).await;
            let _ = tx.send(Internal::Listed { job: id, result, refresh });
        });
    }

    fn listed(&mut self, id: JobId, result: Result<Tree, Error>, refresh: Option<JobState>) {
        let Some(i) = self.idx(id) else { return };
        if self.jobs[i].meta.state != JobState::Reading {
            return;
        }
        match result {
            Ok(tree) => {
                let mut jt = JobTree::from_remote(&tree);
                let job = &mut self.jobs[i];
                if let Some(old) = &job.tree {
                    jt.merge_from(old);
                }
                if !tree.name.trim().is_empty() {
                    job.meta.name = tree.name.clone();
                }
                job.meta.link.kind = if tree.single_file { LinkKind::File } else { LinkKind::Folder };
                let tot = jt.totals();
                job.tree = Some(jt);
                job.meta.state = match refresh {
                    Some(JobState::Running) => JobState::Queued,
                    // список перечитан после перезапуска посреди чтения или ошибки — к выбору файлов
                    Some(JobState::Reading | JobState::Error) | None => JobState::Picking,
                    Some(s) => s,
                };
                job.reopen_if_queued();
                job.meta.error = None;
                job.status = Some(if refresh.is_some() {
                    "Список обновлён.".to_string()
                } else {
                    format!(
                        "Готово к скачиванию: «{}» — папок {}, файлов {}. Отметь нужное и нажми «Скачать».",
                        job.meta.name, tot.dirs, tot.all_files
                    )
                });
                if let (Some(s), Some(t)) = (&self.store, &self.jobs[i].tree)
                    && let Err(e) = s.save_snapshot(&self.jobs[i].meta, t)
                {
                    let msg = format!("Не удалось сохранить список файлов: {e}. Повторите обновление списка.");
                    self.jobs[i].meta.state = JobState::Error;
                    self.jobs[i].meta.error = Some(msg.clone());
                    self.log(Some(id), LogLevel::Error, msg);
                    self.emit_job(i);
                    return;
                }
                self.log(
                    Some(id),
                    LogLevel::Info,
                    format!(
                        "Открыта ссылка «{}»: папок {}, файлов {} ({})",
                        self.jobs[i].meta.name,
                        tot.dirs,
                        tot.all_files,
                        fmt::size(self.jobs[i].tree.as_ref().map(|t| t.totals().bytes).unwrap_or(0))
                    ),
                );
                if let Some(t) = &self.jobs[i].tree {
                    self.emit(Event::TreeReady { job: id, tree: Box::new(t.clone()) });
                }
                self.emit_job(i);
                if let Some(opts) = self.jobs[i].start_after_listing.take() {
                    self.start(id, opts);
                }
            }
            Err(Error::Cancelled) => {}
            Err(e) => {
                let msg = match &e {
                    Error::LinkNotFound(m) => m.clone(),
                    Error::Http { code: 400 | 403 | 404 | 410, .. } => {
                        "Ссылка не открылась: она удалена, неправильная или доступ закрыт.".to_string()
                    }
                    other => format!("Не удалось прочитать ссылку: {other}"),
                };
                let job = &mut self.jobs[i];
                job.meta.state = if job.tree.is_some() { JobState::Paused } else { JobState::Error };
                job.meta.error = Some(msg.clone());
                job.status = None;
                self.save_meta(&self.jobs[i].meta);
                self.log(Some(id), LogLevel::Error, msg);
                self.emit_job(i);
            }
        }
    }

    fn start(&mut self, id: JobId, opts: StartOpts) {
        let Some(i) = self.idx(id) else { return };
        let job = &mut self.jobs[i];
        let Some(tree) = &job.tree else {
            job.start_after_listing = Some(opts);
            return;
        };
        let tot = tree.totals();
        if tot.files == 0 {
            self.log(Some(id), LogLevel::Warn, "Ничего не отмечено.");
            return;
        }
        job.meta.dest = opts.dest.clone();
        job.meta.make_sub = opts.make_sub;
        job.meta.conflict = opts.conflict;
        let root = job.root_dir();

        // что уже скачано полностью и сколько ещё нужно
        let (mut have_files, mut need) = (0usize, 0u64);
        let tree = job.tree.as_mut().unwrap();
        for k in 0..tree.nodes.len() {
            let n = &tree.nodes[k];
            if !n.wants_download() {
                continue;
            }
            let p = tree.local_path(&root, n.id);
            let on_disk = match opts.conflict {
                ConflictMode::Replace => 0,
                ConflictMode::Skip if download::file_len(&p).is_some() => n.size.unwrap_or(0),
                ConflictMode::Resume if download::file_len(&p).is_some_and(|len| Some(len) != n.size) => 0,
                _ => bytes_on_disk(&p, n.size),
            };
            let size = n.size.unwrap_or(0);
            if n.size.is_some() && on_disk == size && download::file_len(&p) == Some(size) {
                have_files += 1;
            }
            need += size.saturating_sub(on_disk);
            tree.nodes[k].done = on_disk;
        }
        if !opts.ignore_space
            && let Some(free) = free_space(&root)
            && free < need
        {
            self.emit(Event::LowSpace { job: id, free, need, opts });
            return;
        }
        if let Err(e) = std::fs::create_dir_all(crate::names::long_path(&root)) {
            let msg = format!("Не получается создать папку {}: {e}", root.display());
            self.log(Some(id), LogLevel::Error, msg.clone());
            let job = &mut self.jobs[i];
            job.meta.error = Some(msg);
            self.emit_job(i);
            return;
        }
        let job = &mut self.jobs[i];
        job.meta.state = JobState::Queued;
        job.meta.error = None;
        job.meta.finished = None;
        job.status = None;
        self.save_meta(&self.jobs[i].meta);
        self.log(Some(id), LogLevel::Info, format!("Скачиваю в: {}", root.display()));
        self.log(
            Some(id),
            LogLevel::Info,
            format!(
                "Файлов: {} ({}). Уже есть: {}. Осталось: {} ({})",
                tot.files,
                fmt::size(tot.bytes),
                have_files + tot.done_files,
                tot.files - tot.done_files - have_files,
                fmt::size(need)
            ),
        );
        if opts.now {
            self.move_job(id, 0);
        }
        if let Some(i) = self.idx(id) {
            self.emit_job(i);
        }
    }

    fn pause(&mut self, id: JobId, reason: Option<String>) {
        let Some(i) = self.idx(id) else { return };
        let job = &mut self.jobs[i];
        if !matches!(job.meta.state, JobState::Queued | JobState::Running | JobState::Error) {
            return;
        }
        job.stop_workers();
        job.meta.state = JobState::Paused;
        job.meta.error = reason.clone();
        job.status = None;
        job.speed = 0.0;
        self.save_meta(&self.jobs[i].meta);
        self.log(Some(id), LogLevel::Info, reason.unwrap_or_else(|| "Пауза.".into()));
        self.emit_job(i);
    }

    fn resume(&mut self, id: JobId) {
        let Some(i) = self.idx(id) else { return };
        let job = &mut self.jobs[i];
        match job.meta.state {
            JobState::Paused | JobState::Error | JobState::Done => {}
            _ => return,
        }
        if job.tree.is_none() {
            job.meta.state = JobState::Reading;
            job.meta.error = None;
            self.emit_job(i);
            self.start_listing(i, None);
            return;
        }
        job.meta.state = JobState::Queued;
        job.meta.error = None;
        job.meta.retry_at = None;
        self.save_meta(&self.jobs[i].meta);
        self.log(Some(id), LogLevel::Info, "Продолжаю.");
        self.emit_job(i);
    }

    fn cancel(&mut self, id: JobId, with_files: bool) {
        let Some(i) = self.idx(id) else { return };
        let mut job = self.jobs.remove(i);
        job.cancel.cancel();
        job.delete_files = with_files;
        if let Some(s) = &self.store
            && let Err(e) = s.delete_job(id)
        {
            tracing::warn!("загрузка не удалилась из базы: {e}");
        }
        self.emit(Event::JobRemoved(id));
        self.renumber();
        if job.workers.is_empty() {
            self.finish_delete(job);
        } else {
            self.deleting.push(job);
        }
    }

    fn finish_delete(&mut self, job: Job) {
        if !job.delete_files {
            return;
        }
        let Some(tree) = job.tree else { return };
        let root = job.meta.root_dir(tree.single_file);
        let tx = self.tx_int.clone();
        let id = job.meta.id;
        let protected: HashSet<_> = self
            .jobs
            .iter()
            .flat_map(|j| {
                let root = j.root_dir();
                j.tree.iter().flat_map(move |t| {
                    let root = root.clone();
                    t.files().filter(|n| n.selected).map(move |n| t.local_path(&root, n.id))
                })
            })
            .collect();
        self.removing
            .insert(id, tree.files().filter(|n| !n.owned.is_empty()).map(|n| tree.local_path(&root, n.id)).collect());
        tokio::task::spawn_blocking(move || {
            let mut dirs = HashSet::new();
            for n in tree.files() {
                let p = tree.local_path(&root, n.id);
                let part = part_path(&p);
                if protected.contains(&p) {
                    continue;
                }
                for f in &n.owned {
                    if (f.path == p || f.path == part || f.path == map_path(&part))
                        && f.unchanged()
                        && std::fs::remove_file(crate::names::long_path(&f.path)).is_ok()
                    {
                        for dir in p.ancestors().skip(1).take_while(|d| *d != root) {
                            dirs.insert(dir.to_owned());
                        }
                        if !tree.single_file && job.meta.make_sub {
                            dirs.insert(root.clone());
                        }
                    }
                }
            }
            let mut dirs: Vec<_> = dirs.into_iter().collect();
            dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
            for d in dirs {
                let _ = std::fs::remove_dir(crate::names::long_path(&d));
            }
            let _ = tx.send(Internal::Deleted { job: id });
        });
    }

    fn set_selection(&mut self, id: JobId, selected: Vec<NodeId>) {
        let Some(i) = self.idx(id) else { return };
        let want: HashSet<NodeId> = selected.into_iter().collect();
        let job = &mut self.jobs[i];
        let Some(tree) = job.tree.as_mut() else { return };
        let mut seq = tree.max_seq();
        let mut changed = Vec::new();
        for k in 0..tree.nodes.len() {
            let n = &mut tree.nodes[k];
            if !n.is_file() || n.skip_reason.is_some() {
                continue;
            }
            let v = want.contains(&n.id);
            if v == n.selected {
                continue;
            }
            n.selected = v;
            if v {
                // новая галочка — в конец очереди
                if !n.status.is_finished() {
                    seq += 1;
                    n.seq = seq;
                    n.status = FileStatus::Queued;
                    n.error = None;
                }
            } else if let Some(w) = job.workers.get(&n.id) {
                // снятая галочка останавливает файл
                w.cancel.cancel();
            }
            changed.push(n.id);
        }
        if changed.is_empty() {
            return;
        }
        if matches!(job.meta.state, JobState::Done | JobState::Error)
            && job.tree.as_ref().unwrap().next_queued().is_some()
        {
            job.meta.state = JobState::Queued;
            job.meta.finished = None;
            job.meta.error = None;
        }
        let tree = self.jobs[i].tree.as_ref().unwrap();
        self.save_nodes(id, tree, &changed);
        self.save_meta(&self.jobs[i].meta);
        self.emit_files(i, &changed);
        self.emit_job(i);
    }

    fn retry(&mut self, id: JobId, node: Option<NodeId>) {
        let Some(i) = self.idx(id) else { return };
        let job = &mut self.jobs[i];
        let Some(tree) = job.tree.as_mut() else {
            self.resume(id);
            return;
        };
        let mut changed = Vec::new();
        for n in tree.nodes.iter_mut() {
            if n.is_file() && n.status == FileStatus::Failed && node.is_none_or(|x| x == n.id) {
                n.status = FileStatus::Queued;
                n.error = None;
                changed.push(n.id);
            }
        }
        if matches!(job.meta.state, JobState::Error | JobState::Done | JobState::Paused) {
            job.meta.state = JobState::Queued;
            job.meta.error = None;
            job.meta.finished = None;
        }
        job.meta.retry_at = None;
        let tree = self.jobs[i].tree.as_ref().unwrap();
        self.save_nodes(id, tree, &changed);
        self.save_meta(&self.jobs[i].meta);
        if !changed.is_empty() {
            self.log(Some(id), LogLevel::Info, format!("Повторяю файлы с ошибкой: {}", changed.len()));
        }
        self.emit_files(i, &changed);
        self.emit_job(i);
    }

    fn move_job(&mut self, id: JobId, to: usize) {
        let Some(i) = self.idx(id) else { return };
        let job = self.jobs.remove(i);
        let to = to.min(self.jobs.len());
        self.jobs.insert(to, job);
        self.renumber();
    }

    fn refresh(&mut self, id: JobId) {
        let Some(i) = self.idx(id) else { return };
        let prev = self.jobs[i].meta.state;
        if matches!(prev, JobState::Reading) {
            return;
        }
        let job = &mut self.jobs[i];
        job.stop_workers();
        job.meta.state = JobState::Reading;
        job.status = Some("Обновляю список с сервера…".into());
        self.emit_job(i);
        let refresh = if self.jobs[i].tree.is_some() { Some(prev) } else { None };
        if self.jobs[i].workers.is_empty() {
            self.start_listing(i, refresh);
        } else {
            self.jobs[i].pending_refresh = refresh;
        }
    }

    // ---------------- внутренние сообщения ----------------

    fn internal(&mut self, m: Internal) {
        match m {
            Internal::Listed { job, result, refresh } => self.listed(job, result, refresh),
            Internal::Status { job, text } => {
                if let Some(i) = self.idx(job) {
                    self.jobs[i].status = Some(text);
                    self.emit_job(i);
                }
            }
            Internal::Log { job, level, text } => {
                if self.idx(job).is_some() {
                    self.log(Some(job), level, text);
                }
            }
            Internal::FileDone { job, node, result, owned } => self.file_done(job, node, result, owned),
            Internal::Deleted { job } => {
                self.removing.remove(&job);
                self.emit(Event::FilesRemoved(job));
            }
            Internal::Unpacking { job, node, owned } => {
                if let Some(i) = self.idx(job)
                    && let Some(t) = self.jobs[i].tree.as_mut()
                    && let Some(n) = t.get_mut(node)
                {
                    n.owned = owned;
                    self.save_nodes(job, self.jobs[i].tree.as_ref().unwrap(), &[node]);
                }
            }
        }
    }

    fn file_done(&mut self, id: JobId, node: NodeId, result: WorkerResult, owned: Vec<OwnedFile>) {
        if let Some(k) = self.deleting.iter().position(|j| j.meta.id == id) {
            if let Some(n) = self.deleting[k].tree.as_mut().and_then(|t| t.get_mut(node)) {
                n.owned = owned;
            }
            self.deleting[k].workers.remove(&node);
            if self.deleting[k].workers.is_empty() {
                let job = self.deleting.remove(k);
                self.finish_delete(job);
            }
            return;
        }
        let Some(i) = self.idx(id) else { return };
        let job = &mut self.jobs[i];
        let worker = job.workers.remove(&node);
        let root = job.root_dir();
        let conflict = job.meta.conflict;
        let Some(tree) = job.tree.as_mut() else { return };
        let path = tree.local_path(&root, node);
        let rel = tree.rel_display(node);
        let Some(n) = tree.get_mut(node) else { return };
        let mut log: Option<(LogLevel, String)> = None;
        let mut pause_reason = None;
        n.owned = owned;
        n.fresh = n.owned.iter().any(|f| f.path == part_path(&path));
        match result {
            WorkerResult::Done(o) => {
                n.status = if o == Outcome::Skipped { FileStatus::Skipped } else { FileStatus::Done };
                n.done = n.size.unwrap_or_else(|| download::file_len(&path).unwrap_or(0));
                n.error = None;

                match o {
                    Outcome::Downloaded => {
                        log = Some((LogLevel::Info, format!("Готово: {rel}  ({})", fmt::size(n.done))))
                    }
                    Outcome::Skipped => {
                        log = Some((
                            LogLevel::Info,
                            format!("Пропущен (уже есть, правило «{}»): {rel}", conflict.title()),
                        ))
                    }
                    Outcome::AlreadyThere => {}
                }
            }
            WorkerResult::Cancelled => {
                n.status = FileStatus::Queued;
                n.done = bytes_on_disk(&path, n.size);
            }
            WorkerResult::Failed(msg) => {
                n.status = FileStatus::Failed;
                n.error = Some(msg);
                n.done = bytes_on_disk(&path, n.size);
            }
            WorkerResult::Limit(msg) => {
                n.status = FileStatus::Failed;
                n.done = bytes_on_disk(&path, n.size);
                let at = Local::now() + chrono::Duration::from_std(self.timing.limit_retry).unwrap_or_default();
                n.error = Some(format!("{msg} Автоповтор в {}.", at.format("%H:%M")));
                job.meta.retry_at = Some(at);
            }
            WorkerResult::DiskFull => {
                n.status = FileStatus::Queued;
                n.done = bytes_on_disk(&path, n.size);
                pause_reason = Some("На диске кончилось место. Освободи место и нажми «Продолжить».".to_string());
            }
        }
        let _ = worker;
        let tree = self.jobs[i].tree.as_ref().unwrap();
        self.save_nodes(id, tree, &[node]);
        if let Some((level, text)) = log {
            self.log(Some(id), level, text);
        }
        self.emit_files(i, &[node]);
        if let Some(r) = pause_reason {
            self.pause(id, Some(r));
        }
        if self.jobs[i].workers.is_empty()
            && let Some(prev) = self.jobs[i].pending_refresh.take()
        {
            self.start_listing(i, Some(prev));
        }
        self.emit_job(i);
    }

    // ---------------- планировщик ----------------

    fn schedule(&mut self) {
        let max_jobs = self.settings.jobs_at_once.clamp(1, 4) as usize;
        let max_files = self.settings.files_at_once.clamp(1, 4) as usize;
        let mut running = self.jobs.iter().filter(|j| j.meta.state == JobState::Running).count();
        // настройки уменьшили прямо во время скачивания: лишние загрузки — обратно в очередь
        if running > max_jobs {
            let mut extra = running - max_jobs;
            for i in (0..self.jobs.len()).rev() {
                if extra == 0 {
                    break;
                }
                if self.jobs[i].meta.state == JobState::Running {
                    let job = &mut self.jobs[i];
                    job.stop_workers();
                    job.meta.state = JobState::Queued;
                    job.speed = 0.0;
                    extra -= 1;
                    running -= 1;
                    let id = job.meta.id;
                    self.save_meta(&self.jobs[i].meta);
                    self.log(Some(id), LogLevel::Info, "Ссылок одновременно стало меньше — эта подождёт в очереди.");
                    self.emit_job(i);
                }
            }
        }
        for i in 0..self.jobs.len() {
            if running >= max_jobs {
                break;
            }
            if self.jobs[i].meta.state == JobState::Queued {
                let job = &mut self.jobs[i];
                job.meta.state = JobState::Running;
                job.speed = 0.0;
                job.last_received = job.received.load(Ordering::Relaxed);
                job.status = None;
                running += 1;
                self.save_meta(&self.jobs[i].meta);
                self.emit_job(i);
            }
        }
        for i in 0..self.jobs.len() {
            if self.jobs[i].meta.state != JobState::Running {
                continue;
            }
            // файлов одновременно стало меньше — останавливаем самые новые, они вернутся в очередь
            let mut live: Vec<(Instant, NodeId)> = self.jobs[i]
                .workers
                .iter()
                .filter(|(_, w)| !w.cancel.is_cancelled())
                .map(|(id, w)| (w.started, *id))
                .collect();
            if live.len() > max_files {
                live.sort();
                for (_, id) in &live[max_files..] {
                    self.jobs[i].workers[id].cancel.cancel();
                }
            }
            while self.jobs[i].workers.len() < max_files {
                let Some(next) = self.jobs[i].tree.as_ref().and_then(|t| t.next_queued()) else { break };
                let job = &self.jobs[i];
                let path = job.tree.as_ref().unwrap().local_path(&job.root_dir(), next);
                if self.jobs.iter().chain(&self.deleting).flat_map(|j| j.workers.values()).any(|w| w.path == path)
                    || self.removing.values().any(|paths| paths.contains(&path))
                {
                    break;
                }
                self.spawn_worker(i, next);
            }
            if self.jobs[i].workers.is_empty() && self.jobs[i].tree.as_ref().is_some_and(|t| t.next_queued().is_none())
            {
                self.finish_job(i);
            }
        }
        let any_running = self.jobs.iter().any(|j| j.meta.state == JobState::Running);
        self.sleep.set(any_running && self.settings.prevent_sleep);
    }

    fn spawn_worker(&mut self, i: usize, node: NodeId) {
        let provider_id = self.jobs[i].meta.link.provider;
        let Some(provider) = self.provider(provider_id) else { return };
        let id = self.jobs[i].meta.id;
        let cancel = self.jobs[i].cancel.child_token();
        let ctx = self.make_ctx(id, provider_id, cancel.clone());
        let verify = self.settings.verify_hash;
        let job = &mut self.jobs[i];
        let root = job.root_dir();
        let conflict = job.meta.conflict;
        let tree = job.tree.as_mut().unwrap();
        let path = tree.local_path(&root, node);
        let rel = tree.rel_display(node);
        let n = tree.get_mut(node).unwrap();
        let first_time = n.attempts == 0;
        let unpack = self.settings.unpack_zip && n.unpack;
        let previous = n.owned.clone();
        let fresh = n.fresh && previous.iter().any(|f| f.path == part_path(&path) && f.unchanged());
        n.attempts += 1;
        n.status = FileStatus::Active;
        n.error = None;
        let target = Target {
            path,
            name: n.name.clone(),
            size: n.size,
            md5: n.md5.clone(),
            sha256: n.sha256.clone(),
            conflict,
            first_time,
            fresh,
            verify,
            single_stream: false,
        };
        let remote = RemoteFile { name: n.name.clone(), remote: n.remote.clone(), size: n.size };
        let progress = Arc::new(AtomicU64::new(n.done));
        job.workers.insert(
            node,
            Worker { path: target.path.clone(), cancel, progress: progress.clone(), started: Instant::now() },
        );
        let tx = self.tx_int.clone();
        let tx_log = self.tx_int.clone();
        let w = WorkerCtx {
            ctx,
            shared: self.shared.clone(),
            provider,
            provider_id,
            link: job.meta.link.clone(),
            remote,
            target,
            rel,
            progress,
            received: job.received.clone(),
            net_since: job.net_since.clone(),
            fail_limit: self.timing.fail_limit,
            log: Arc::new(move |level, text| {
                let _ = tx_log.send(Internal::Log { job: id, level, text });
            }),
        };
        let tree = self.jobs[i].tree.as_ref().unwrap();
        self.save_nodes(id, tree, &[node]);
        self.emit_files(i, &[node]);
        tokio::spawn(async move {
            let path = w.target.path.clone();
            let part = w.target.part_path();
            let partial = [part.clone(), map_path(&part)];
            let before = partial.each_ref().map(|p| OwnedFile::capture(p));
            let retry_zip = unpack && previous.iter().any(|f| f.path == path && f.unchanged());
            let mut result = if retry_zip { WorkerResult::Done(Outcome::Downloaded) } else { worker::run(w).await };
            let mut owned = Vec::new();
            if matches!(result, WorkerResult::Done(Outcome::Downloaded)) {
                if let Some(f) = OwnedFile::capture(&path) {
                    owned.push(f);
                }
                if unpack {
                    let _ = tx.send(Internal::Status {
                        job: id, text: format!("Распаковываю {}…", path.display())
                    });
                    let _ = tx.send(Internal::Unpacking { job: id, node, owned: owned.clone() });
                    let zip = path.clone();
                    match tokio::task::spawn_blocking(move || unzip::unzip(&zip)).await {
                        Ok(Ok((dir, count))) => {
                            let _ = tx.send(Internal::Log {
                                job: id,
                                level: LogLevel::Info,
                                text: format!("Распаковано: {} — {}", dir.display(), fmt::files(count)),
                            });
                            if owned.first().is_some_and(OwnedFile::unchanged) && download::remove(&path).is_ok() {
                                owned.clear();
                            }
                        }
                        Ok(Err(e)) => {
                            result = WorkerResult::Failed(format!(
                                "Не распаковался архив {}: {e}. Архив сохранён.",
                                path.display()
                            ))
                        }
                        Err(e) => result = WorkerResult::Failed(format!("Ошибка распаковки: {e}")),
                    }
                }
            } else {
                for (p, old) in partial.iter().zip(before) {
                    if let Some(f) = OwnedFile::capture(p)
                        && (old.is_none()
                            || previous.contains(&f)
                            || old.as_ref().is_some_and(|o| previous.contains(o)))
                    {
                        owned.push(f);
                    }
                }
            }
            let _ = tx.send(Internal::FileDone { job: id, node, result, owned });
        });
    }

    fn finish_job(&mut self, i: usize) {
        let job = &mut self.jobs[i];
        let Some(tree) = &job.tree else { return };
        let tot = tree.totals();
        let id = job.meta.id;
        let dir = job.root_dir();
        job.meta.finished = Some(Local::now());
        job.speed = 0.0;
        job.status = None;
        let ok = tot.failed == 0;
        if ok {
            job.meta.state = JobState::Done;
            job.meta.error = None;
            job.meta.retry_at = None;
        } else {
            job.meta.state = JobState::Error;
            let mut msg = format!("Не скачалось файлов: {}. Нажми «Повторить», чтобы попробовать ещё раз.", tot.failed);
            if let Some(at) = job.meta.retry_at {
                msg = format!("Не скачалось файлов: {}. Повторю сам в {}.", tot.failed, at.format("%H:%M"));
            }
            job.meta.error = Some(msg);
        }
        let name = job.meta.name.clone();
        self.save_meta(&self.jobs[i].meta);
        if ok {
            self.log(Some(id), LogLevel::Info, "Готово! Всё скачано.");
        } else {
            self.log(Some(id), LogLevel::Warn, format!("Готово с ошибками: не скачалось {}.", tot.failed));
        }
        self.emit_job(i);
        self.emit(Event::Finished { job: id, name, ok, failed: tot.failed, dir });
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f64().max(0.001);
        self.last_tick = now;
        self.ticks += 1;
        let mut total_speed = 0.0;
        for i in 0..self.jobs.len() {
            let job = &mut self.jobs[i];
            if job.meta.state != JobState::Running {
                continue;
            }
            job.spent += dt;
            job.meta.spent_secs = job.spent as u64;
            let r = job.received.load(Ordering::Relaxed);
            let inst = r.saturating_sub(job.last_received) as f64 / dt;
            job.last_received = r;
            // сглаживание: 0,8 × прежняя + 0,2 × новая
            job.speed = if job.speed <= 0.0 { inst } else { 0.8 * job.speed + 0.2 * inst };
            total_speed += job.speed;
            let active: Vec<(NodeId, u64)> =
                job.workers.iter().map(|(id, w)| (*id, w.progress.load(Ordering::Relaxed))).collect();
            let s = job.summary();
            self.emit(Event::Progress { job: s.id, done: s.done, total: s.total, speed: s.speed, active });
            self.emit(Event::Job(s));
            // раз в ~5 с запоминаем, сколько скачано у идущих файлов
            if self.ticks.is_multiple_of(12) {
                let job = &mut self.jobs[i];
                let ids: Vec<NodeId> = job.workers.keys().copied().collect();
                if let Some(t) = job.tree.as_mut() {
                    for id in &ids {
                        if let (Some(n), Some(w)) = (t.get_mut(*id), job.workers.get(id)) {
                            n.done = w.progress.load(Ordering::Relaxed);
                        }
                    }
                }
                let job = &self.jobs[i];
                if let Some(t) = &job.tree {
                    self.save_nodes(job.meta.id, t, &ids);
                }
            }
        }
        self.emit(Event::Speed(total_speed));

        // автоповтор после лимита сервиса
        let due: Vec<JobId> = self
            .jobs
            .iter()
            .filter(|j| j.meta.state == JobState::Error && j.meta.retry_at.is_some_and(|t| t <= Local::now()))
            .map(|j| j.meta.id)
            .collect();
        for id in due {
            self.log(Some(id), LogLevel::Info, "Пробую снова после лимита сервиса.");
            self.retry(id, None);
        }
    }
}

fn next_temp_id(jobs: &[Job]) -> JobId {
    jobs.iter().map(|j| j.meta.id).max().unwrap_or(0) + 1
}

/// Имя загрузки до чтения ссылки: последняя часть адреса.
fn guess_name(url: &str) -> String {
    let u = url.split(['?', '#']).next().unwrap_or(url).trim_end_matches('/');
    let last = u.rsplit('/').next().unwrap_or(u);
    let decoded = percent_decode(last);
    if decoded.is_empty() { url.to_string() } else { decoded }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Some(Ok(v)) = s.get(i + 1..i + 3).map(|h| u8::from_str_radix(h, 16))
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

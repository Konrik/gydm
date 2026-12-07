//! Окно: держит копию состояния движка, рисует её и превращает нажатия в команды.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use gydm_core::engine::{Command, EngineHandle, Event, JobSummary, LogEntry, LogLevel, StartOpts};
use gydm_core::provider::{detect, split_links};
use gydm_core::settings::{Paths, Settings, Theme};
use gydm_core::tree::JobTree;
use gydm_core::update::{self, InstallKind, Release};
use gydm_core::{ConflictMode, FileStatus, JobId, JobState, NodeId, Provider, ProviderId, fmt};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::accounts::{Accounts, Keys};
use crate::view::{self, TreeView};
use crate::{Account, DoneItem, JobItem, LogLine, MainWindow, Row, SettingsData, SettingsWindow, UpdateWindow};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum View {
    Empty,
    Job,
    New,
}

/// Вопрос, на который ждём ответ.
enum Ask {
    LowSpace { job: JobId, opts: StartOpts },
    Delete { job: JobId, with_files: bool },
    Close,
    Disconnect(ProviderId),
    ClearDone,
    Info,
}

/// Сообщения в окно из фоновых задач.
pub enum UiMsg {
    AccountDone(ProviderId, Result<(), String>),
    AccountGone(ProviderId),
    Folder(Option<PathBuf>, bool /* для настроек */),
    UpdateChecked { manual: bool, result: Result<Release, String> },
    UpdateProgress(u64, Option<u64>),
    UpdateDownloaded(Result<PathBuf, String>),
}

/// Что сделать после закрытия окна (когда движок уже остановился).
#[derive(Debug, Clone)]
pub enum ExitAction {
    /// Запустить установщик обновления поверх; `relaunch` — потом открыть программу.
    Installer { path: PathBuf, relaunch: bool },
    /// Переносимая версия: заменить gydm.exe из архива.
    Portable { zip: PathBuf, relaunch: bool },
}

#[derive(Debug, Clone, PartialEq)]
enum Upd {
    Idle,
    Checking,
    /// Скачиваем файл обновления.
    Downloading,
    /// Скачано, ждёт установки.
    Ready(PathBuf),
    Failed,
}

#[derive(Default)]
struct Dirty {
    sidebar: bool,
    job: bool,
    rows: bool,
    progress: bool,
    log: bool,
}

pub struct Controller {
    ui: Weak<MainWindow>,
    engine: EngineHandle,
    providers: Vec<Arc<dyn Provider>>,
    pub paths: Paths,
    pub settings: Settings,
    rt: tokio::runtime::Handle,
    accounts: Arc<Accounts>,
    ui_tx: mpsc::Sender<UiMsg>,
    ui_rx: mpsc::Receiver<UiMsg>,

    jobs: HashMap<JobId, JobSummary>,
    order: Vec<JobId>,
    trees: HashMap<JobId, JobTree>,
    progress: HashMap<JobId, HashMap<NodeId, u64>>,
    logs: HashMap<JobId, Vec<LogEntry>>,
    expanded: HashMap<JobId, HashSet<NodeId>>,
    requested_tree: HashSet<JobId>,

    current: Option<JobId>,
    view: View,
    prev_view: View,
    new_job: Option<JobId>,
    awaiting_new: usize,
    restored: bool,
    /// Пользователь сам выбрал загрузку — не переключаемся на идущую.
    user_picked: bool,

    rows: Vec<NodeId>,
    row_of: HashMap<NodeId, usize>,
    rows_model: Rc<VecModel<Row>>,
    last_click: Option<NodeId>,
    search: String,
    tab: i32,
    speed: f64,
    busy_accounts: HashSet<ProviderId>,
    /// Ожидание входа в браузере: «отменить» обрывает его и освобождает порт.
    logins: HashMap<ProviderId, tokio::task::AbortHandle>,

    ask: Option<Ask>,
    toast_until: Option<Instant>,
    settings_window: Option<SettingsWindow>,
    taskbar: Option<crate::taskbar::Taskbar>,
    pub close_now: bool,
    /// Значок в трее есть — крестик может прятать окно туда.
    pub tray_available: bool,
    dirty: Dirty,

    /// Что отмечено в движке (для загрузок, где галочки ещё не подтвердили).
    confirmed: HashMap<JobId, HashSet<NodeId>>,
    /// Загрузки, где галочки поменяли, но не нажали «Скачать отмеченные».
    drafts: HashSet<JobId>,

    upd: Upd,
    release: Option<Release>,
    update_window: Option<UpdateWindow>,
    /// Окно обновления закрыли «Позже» после скачивания — ставим при выходе.
    install_on_exit: bool,
    update_status: String,
    pub on_exit: Option<ExitAction>,
    me: std::rc::Weak<RefCell<Controller>>,
}

pub type Shared = Rc<RefCell<Controller>>;

impl Controller {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ui: &MainWindow,
        engine: EngineHandle,
        providers: Vec<Arc<dyn Provider>>,
        paths: Paths,
        settings: Settings,
        rt: tokio::runtime::Handle,
        accounts: Arc<Accounts>,
    ) -> Shared {
        let (ui_tx, ui_rx) = mpsc::channel();
        let rows_model = Rc::new(VecModel::<Row>::default());
        ui.set_rows(ModelRc::from(rows_model.clone()));
        let c = Controller {
            ui: ui.as_weak(),
            engine,
            providers,
            paths,
            settings,
            rt,
            accounts,
            ui_tx,
            ui_rx,
            jobs: HashMap::new(),
            order: Vec::new(),
            trees: HashMap::new(),
            progress: HashMap::new(),
            logs: HashMap::new(),
            expanded: HashMap::new(),
            requested_tree: HashSet::new(),
            current: None,
            view: View::Empty,
            prev_view: View::Empty,
            new_job: None,
            awaiting_new: 0,
            restored: false,
            user_picked: false,
            rows: Vec::new(),
            row_of: HashMap::new(),
            rows_model,
            last_click: None,
            search: String::new(),
            tab: 0,
            speed: 0.0,
            busy_accounts: HashSet::new(),
            logins: HashMap::new(),
            ask: None,
            toast_until: None,
            settings_window: None,
            taskbar: None,
            close_now: false,
            tray_available: false,
            dirty: Dirty { sidebar: true, job: true, ..Default::default() },
            confirmed: HashMap::new(),
            drafts: HashSet::new(),
            upd: Upd::Idle,
            release: None,
            update_window: None,
            install_on_exit: false,
            update_status: String::new(),
            on_exit: None,
            me: std::rc::Weak::new(),
        };
        let c = Rc::new(RefCell::new(c));
        c.borrow_mut().me = Rc::downgrade(&c);
        c.borrow_mut().apply_theme();
        c.borrow_mut().refresh_accounts();
        c
    }

    fn ui(&self) -> MainWindow {
        self.ui.upgrade().expect("окно живо")
    }

    fn send(&self, c: Command) {
        self.engine.send(c);
    }

    // ---------------- события движка ----------------

    pub fn pump(&mut self, events: &mut UnboundedReceiver<Event>) {
        let mut n = 0;
        while let Ok(ev) = events.try_recv() {
            self.on_event(ev);
            n += 1;
            if n > 5000 {
                break;
            }
        }
        while let Ok(m) = self.ui_rx.try_recv() {
            self.on_msg(m);
        }
        self.maybe_auto_install();
        if self.toast_until.is_some_and(|t| t <= Instant::now()) {
            self.toast_until = None;
            self.ui().set_toast(SharedString::default());
        }
        self.flush();
    }

    fn on_event(&mut self, ev: Event) {
        match ev {
            Event::Job(s) => self.on_job(s),
            Event::JobRemoved(id) => {
                self.jobs.remove(&id);
                self.order.retain(|x| *x != id);
                self.trees.remove(&id);
                self.progress.remove(&id);
                self.logs.remove(&id);
                self.confirmed.remove(&id);
                self.drafts.remove(&id);
                if self.new_job == Some(id) {
                    self.new_job = None;
                    if self.view == View::New {
                        self.set_new_step(0);
                    }
                }
                if self.current == Some(id) {
                    self.current = None;
                    self.pick_default_view();
                }
                self.dirty.sidebar = true;
            }
            Event::Order(v) => {
                self.order = v;
                self.dirty.sidebar = true;
            }
            Event::TreeReady { job, tree } => {
                let mut tree = *tree;
                tree.lock_finished = self.jobs.get(&job).is_some_and(|j| started(j.state));
                self.confirmed.insert(job, tree.selection().into_iter().collect());
                self.drafts.remove(&job);
                self.expanded.entry(job).or_insert_with(|| {
                    // раскрыты папки верхнего уровня
                    tree.children(None).filter(|n| n.is_dir).map(|n| n.id).collect()
                });
                let prog = self.progress.entry(job).or_default();
                prog.clear();
                for n in tree.files().filter(|n| n.status == FileStatus::Active) {
                    prog.insert(n.id, n.done);
                }
                self.trees.insert(job, tree);
                if self.shown_job() == Some(job) {
                    self.dirty.rows = true;
                    self.dirty.job = true;
                    if self.view == View::New {
                        self.set_new_step(2);
                    }
                }
            }
            Event::Files { job, files } => {
                if let Some(t) = self.trees.get_mut(&job) {
                    let prog = self.progress.entry(job).or_default();
                    let draft = self.drafts.contains(&job);
                    let conf = self.confirmed.entry(job).or_default();
                    for f in files {
                        if f.selected {
                            conf.insert(f.node);
                        } else {
                            conf.remove(&f.node);
                        }
                        if let Some(n) = t.get_mut(f.node) {
                            n.status = f.status;
                            // свои неподтверждённые галочки не затираем
                            if !draft {
                                n.selected = f.selected;
                            }
                            n.done = f.done;
                            n.error = f.error;
                        }
                        if f.status == FileStatus::Active {
                            prog.insert(f.node, f.done);
                        } else {
                            prog.remove(&f.node);
                        }
                    }
                    if self.shown_job() == Some(job) {
                        self.dirty.rows = true;
                    }
                }
            }
            Event::Progress { job, active, .. } => {
                let prog = self.progress.entry(job).or_default();
                for (id, b) in active {
                    prog.insert(id, b);
                }
                if self.shown_job() == Some(job) {
                    self.dirty.progress = true;
                }
            }
            Event::Speed(v) => {
                if (v - self.speed).abs() > 1.0 || (v == 0.0) != (self.speed == 0.0) {
                    self.speed = v;
                    self.update_speed_text();
                }
            }
            Event::Log(e) => {
                let Some(job) = e.job else { return };
                let v = self.logs.entry(job).or_default();
                if v.last().is_some_and(|l| l.time == e.time && l.text == e.text) {
                    return;
                }
                v.push(e);
                if v.len() > 3000 {
                    v.drain(0..500);
                }
                if self.current == Some(job) && self.tab == 3 {
                    self.dirty.log = true;
                }
            }
            Event::LowSpace { job, free, need, opts } => {
                let ui = self.ui();
                self.ask = Some(Ask::LowSpace { job, opts });
                ui.set_ask_title("Мало места".into());
                ui.set_ask_text(
                    format!(
                        "На диске свободно {}, а нужно ещё {}. Всё равно начать?",
                        fmt::size(free),
                        fmt::size(need)
                    )
                    .into(),
                );
                ui.set_ask_yes("Начать".into());
                ui.set_ask_no("Отмена".into());
                ui.set_ask_danger(false);
                ui.set_ask_visible(true);
            }
            Event::BadLink { url } => {
                if self.awaiting_new > 0 {
                    self.awaiting_new -= 1;
                }
                let msg = format!(
                    "Не понимаю ссылку «{url}». Поддерживаются Google Drive, Яндекс Диск, Dropbox и Облако Mail.ru."
                );
                if self.view == View::New {
                    self.ui().set_new_error(msg.into());
                    self.set_new_step(0);
                } else {
                    self.toast(&msg);
                }
            }
            Event::Finished { name, ok, failed, dir, job } => {
                if self.settings.notify {
                    let body = if ok {
                        format!("«{name}» скачано в {}", dir.display())
                    } else {
                        format!("«{name}»: не скачалось файлов: {failed}. Откройте загрузку, чтобы повторить.")
                    };
                    #[cfg(windows)]
                    let body = format!("{body}\nНажмите, чтобы открыть папку.");
                    crate::platform::notify(
                        if ok { "Готово! Всё скачано." } else { "Готово с ошибками" },
                        &body,
                        Some(&dir),
                    );
                }
                if self.current == Some(job) {
                    self.dirty.job = true;
                }
            }
            Event::Restored { jobs } => {
                self.restored = true;
                if jobs > 0 && self.view == View::Empty {
                    self.pick_default_view();
                }
            }
        }
    }

    fn on_job(&mut self, s: JobSummary) {
        let id = s.id;
        let is_new = !self.jobs.contains_key(&id);
        if is_new && !self.order.contains(&id) {
            self.order.push(id);
        }
        let prev_state = self.jobs.get(&id).map(|p| p.state);
        let state = s.state;
        self.jobs.insert(id, s);
        if let Some(t) = self.trees.get_mut(&id) {
            t.lock_finished = started(state);
        }
        self.dirty.sidebar = true;

        if is_new && self.awaiting_new > 0 && state == JobState::Reading {
            self.awaiting_new -= 1;
            if self.view == View::New && self.new_job.is_none() {
                self.new_job = Some(id);
                self.set_new_step(1);
            }
        }
        if self.new_job == Some(id) {
            match state {
                JobState::Reading => {
                    let st = self.jobs[&id].status.clone().unwrap_or_default();
                    self.ui().set_new_reading(st.into());
                }
                JobState::Picking => {
                    if !self.trees.contains_key(&id) {
                        self.request_tree(id);
                    }
                }
                JobState::Error if prev_state == Some(JobState::Reading) => {
                    let err = self.jobs[&id].error.clone().unwrap_or_default();
                    // загрузка с нерабочей ссылкой не нужна в очереди
                    self.send(Command::Cancel { job: id, with_files: false });
                    self.new_job = None;
                    if self.view == View::New {
                        self.ui().set_new_error(err.into());
                        self.set_new_step(0);
                    }
                }
                JobState::Queued | JobState::Running => {
                    // начали — показываем загрузку
                    self.new_job = None;
                    self.current = Some(id);
                    self.set_view(View::Job);
                }
                _ => {}
            }
        }
        // пока пользователь ничего не выбрал сам — показываем то, что качается
        if !self.user_picked
            && state == JobState::Running
            && prev_state != Some(JobState::Running)
            && matches!(self.view, View::Job | View::Empty)
            && self.current != Some(id)
        {
            self.current = Some(id);
            self.set_view(View::Job);
        }
        if self.current == Some(id) && self.view == View::Job {
            self.dirty.job = true;
            if prev_state != Some(state) {
                self.dirty.rows = true;
            }
        }
        if self.view == View::Empty && self.restored && self.awaiting_new == 0 {
            self.pick_default_view();
        }
    }

    fn on_msg(&mut self, m: UiMsg) {
        match m {
            UiMsg::AccountDone(p, r) => {
                self.logins.remove(&p);
                if !self.busy_accounts.remove(&p) {
                    return; // вход уже отменили
                }
                match r {
                    Ok(()) => self.toast(&format!("{}: вход выполнен.", p.title())),
                    Err(e) => {
                        let title = if e.starts_with("Вход выполнен") {
                            "Вход не сохранился"
                        } else {
                            "Вход не удался"
                        };
                        self.info(title, &e)
                    }
                }
                self.refresh_accounts();
            }
            UiMsg::AccountGone(p) => {
                self.toast(&format!("{}: аккаунт отключён.", p.title()));
                self.refresh_accounts();
            }
            UiMsg::Folder(Some(p), for_settings) => {
                let s = p.display().to_string();
                if for_settings {
                    if let Some(w) = &self.settings_window {
                        let mut d = w.get_data();
                        d.download_dir = s.into();
                        w.set_data(d);
                    }
                } else {
                    self.ui().set_new_dest(s.into());
                }
            }
            UiMsg::Folder(None, _) => {}
            UiMsg::UpdateChecked { manual, result } => self.update_checked(manual, result),
            UiMsg::UpdateProgress(got, total) => {
                if let Some(w) = &self.update_window {
                    let pct = total.map(|t| got as f32 * 100.0 / t.max(1) as f32).unwrap_or(0.0);
                    w.set_pct(pct);
                    w.set_status(
                        match total {
                            Some(t) => format!("Скачиваю обновление: {} из {}", fmt::size(got), fmt::size(t)),
                            None => format!("Скачиваю обновление: {}", fmt::size(got)),
                        }
                        .into(),
                    );
                }
            }
            UiMsg::UpdateDownloaded(r) => self.update_downloaded(r),
        }
    }

    // ---------------- что показываем ----------------

    /// Загрузка, чьё дерево сейчас на экране.
    fn shown_job(&self) -> Option<JobId> {
        match self.view {
            View::Job => self.current,
            View::New => self.new_job,
            View::Empty => None,
        }
    }

    fn set_view(&mut self, v: View) {
        if self.view != v {
            self.prev_view = self.view;
        }
        self.view = v;
        let ui = self.ui();
        ui.set_view(match v {
            View::Empty => 0,
            View::Job => 1,
            View::New => 2,
        });
        self.search.clear();
        ui.set_search(SharedString::default());
        ui.set_mask(SharedString::default());
        self.last_click = None;
        if let Some(j) = self.shown_job()
            && !self.trees.contains_key(&j)
        {
            self.request_tree(j);
        }
        self.dirty.job = true;
        self.dirty.rows = true;
        self.dirty.log = true;
        self.dirty.sidebar = true;
    }

    fn request_tree(&mut self, job: JobId) {
        self.requested_tree.insert(job);
        self.send(Command::GetTree { job });
    }

    fn pick_default_view(&mut self) {
        let first = self
            .order
            .iter()
            .find(|id| self.jobs.get(id).is_some_and(|j| j.state != JobState::Done))
            .or_else(|| self.order.first())
            .copied();
        match first {
            Some(id) => self.select_job(id),
            None => {
                if self.view != View::New {
                    self.set_view(View::Empty);
                }
            }
        }
    }

    /// Выбор загрузки щелчком в боковой панели.
    pub fn pick(&mut self, id: JobId) {
        self.user_picked = true;
        self.select_job(id);
    }

    pub fn select_job(&mut self, id: JobId) {
        let Some(s) = self.jobs.get(&id).cloned() else { return };
        match s.state {
            JobState::Reading | JobState::Picking => {
                self.new_job = Some(id);
                self.set_view(View::New);
                self.set_new_step(if s.state == JobState::Reading { 1 } else { 2 });
                let ui = self.ui();
                ui.set_new_link(s.url.clone().into());
                ui.set_new_error(SharedString::default());
                ui.set_new_dest(s.dest.display().to_string().into());
                ui.set_new_make_sub(s.make_sub);
                ui.set_new_conflict(s.conflict.index() as i32);
                self.update_detected(&s.url.clone());
            }
            _ => {
                self.current = Some(id);
                self.set_view(View::Job);
            }
        }
    }

    fn set_new_step(&mut self, step: i32) {
        let ui = self.ui();
        ui.set_new_step(step);
        if step == 2 {
            ui.set_new_error(SharedString::default());
        }
        self.dirty.rows = true;
        self.dirty.job = true;
    }

    // ---------------- отрисовка ----------------

    fn flush(&mut self) {
        let d = std::mem::take(&mut self.dirty);
        if d.sidebar {
            self.refresh_sidebar();
        }
        if d.job {
            self.refresh_job();
        }
        if d.rows {
            self.rebuild_rows();
        } else if d.progress {
            self.update_progress_rows();
        }
        if d.log || (d.job && self.tab == 3) {
            self.refresh_log();
        }
        if d.sidebar || d.job || d.progress {
            self.refresh_title();
        }
    }

    fn refresh_sidebar(&mut self) {
        let ui = self.ui();
        let mut q: Vec<JobItem> = Vec::new();
        let mut done: Vec<DoneItem> = Vec::new();
        for id in &self.order {
            let Some(s) = self.jobs.get(id) else { continue };
            if s.state == JobState::Done {
                done.push(view::done_item(s));
            } else {
                q.push(view::job_item(s));
            }
        }
        // свежие готовые — сверху
        done.reverse();
        ui.set_jobs(ModelRc::new(VecModel::from(q)));
        ui.set_done(ModelRc::new(VecModel::from(done)));
        let cur = match self.view {
            View::Job => self.current,
            View::New => self.new_job,
            View::Empty => None,
        };
        ui.set_current_job(cur.map(|c| c as i32).unwrap_or(-1));
    }

    fn update_speed_text(&self) {
        let lim = self.settings.speed_limit_kb;
        let limit = if lim == 0 {
            "без лимита".to_string()
        } else {
            format!("лимит {}/с", fmt::size(lim * 1024))
        };
        let sp = if self.speed > 0.0 { fmt::speed(self.speed) } else { "0 КБ/с".into() };
        let ui = self.ui();
        ui.set_speed_text(format!("↓ {sp} · {limit}").into());
        // в узкой панели — число и единицы в две строки
        ui.set_speed_short(if self.speed > 0.0 { sp.replacen(' ', "\n", 1).into() } else { "".into() });
    }

    /// Общий процент — в заголовке окна и на кнопке в панели задач.
    fn refresh_title(&mut self) {
        let running: Vec<&JobSummary> = self.jobs.values().filter(|j| j.state == JobState::Running).collect();
        let (d, t) = running.iter().fold((0u64, 0u64), |a, j| (a.0 + j.done, a.1 + j.total));
        let title = if running.is_empty() {
            "GYDM — Загрузчик".to_string()
        } else {
            let p = if t == 0 { 0.0 } else { d as f64 * 100.0 / t as f64 };
            format!("{:.0}% — GYDM", p.floor())
        };
        let ui = self.ui();
        ui.set_window_title(title.into());
        let state =
            if running.is_empty() { crate::taskbar::TaskbarState::None } else { crate::taskbar::TaskbarState::Normal };
        self.taskbar.get_or_insert_with(crate::taskbar::Taskbar::new).set(ui.window(), state, d, t);
    }

    fn refresh_job(&mut self) {
        let ui = self.ui();
        let Some(id) = self.shown_job() else { return };
        let Some(s) = self.jobs.get(&id) else { return };
        ui.set_job_badge(view::badge(s.provider));
        ui.set_job_service(s.provider.title().into());
        ui.set_job_title(s.name.clone().into());
        ui.set_job_url(s.url.trim_start_matches("https://").trim_start_matches("http://").to_string().into());
        ui.set_job_dir(s.dir.display().to_string().into());
        ui.set_job_state(view::state_str(s.state).into());
        ui.set_job_error(s.error.clone().unwrap_or_default().into());
        ui.set_job_note(s.note.clone().unwrap_or_default().into());
        let status = match s.state {
            JobState::Running | JobState::Reading => s.status.clone().unwrap_or_default(),
            JobState::Done => format!("Готово! Всё скачано в {}", s.dir.display()),
            _ => String::new(),
        };
        ui.set_job_status(status.into());
        ui.set_job_stats(ModelRc::new(VecModel::from(view::stats(s))));
        ui.set_job_pct(view::job_pct(s));
        ui.set_files_count(s.all_files as i32);
        let (pending, add) = self.pending_text(id);
        ui.set_sel_pending(pending.into());
        ui.set_sel_pending_add(add);
        if self.view == View::New {
            let t = self.trees.get(&id);
            let tot = t.map(|t| t.totals()).unwrap_or_default();
            ui.set_new_single_file(t.is_some_and(|t| t.single_file));
            ui.set_new_summary(format!("Выбрано: {}, {}", fmt::files(tot.files), fmt::size(tot.bytes)).into());
            ui.set_new_can_start(tot.files > 0);
            if s.state == JobState::Reading {
                ui.set_new_reading(s.status.clone().unwrap_or_default().into());
            }
        }
    }

    fn tree_view<'a>(
        &'a self,
        job: JobId,
        tree: &'a JobTree,
        empty: &'a HashSet<NodeId>,
        no_prog: &'a HashMap<NodeId, u64>,
    ) -> TreeView<'a> {
        let s = self.jobs.get(&job);
        TreeView {
            tree,
            expanded: self.expanded.get(&job).unwrap_or(empty),
            search: &self.search,
            progress: self.progress.get(&job).unwrap_or(no_prog),
            state: s.map(|s| s.state).unwrap_or(JobState::Picking),
            speed: s.map(|s| s.speed).unwrap_or(0.0),
            confirmed: if self.drafts.contains(&job) { self.confirmed.get(&job) } else { None },
        }
    }

    fn rebuild_rows(&mut self) {
        let ui = self.ui();
        let Some(job) = self.shown_job() else {
            self.rows_model.set_vec(Vec::new());
            self.rows.clear();
            self.row_of.clear();
            return;
        };
        let Some(tree) = self.trees.get(&job) else {
            self.rows_model.set_vec(Vec::new());
            self.rows.clear();
            self.row_of.clear();
            return;
        };
        let empty = HashSet::new();
        let no_prog = HashMap::new();
        let tv = self.tree_view(job, tree, &empty, &no_prog);
        let vis = tv.visible();
        let rows: Vec<Row> = vis.iter().map(|id| tv.row(*id)).collect();
        let active = tv.flat(|n| n.status == FileStatus::Active, false);
        let errors = tv.flat(|n| n.status == FileStatus::Failed, true);
        let exts: Vec<SharedString> = std::iter::once(SharedString::from("Все типы"))
            .chain(tree.extensions().into_iter().take(30).map(|(e, n)| format!(".{e} · {n}").into()))
            .collect();
        self.row_of = vis.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        self.rows = vis;
        self.rows_model.set_vec(rows);
        ui.set_active_rows(ModelRc::new(VecModel::from(active)));
        ui.set_error_rows(ModelRc::new(VecModel::from(errors)));
        ui.set_extensions(ModelRc::new(VecModel::from(exts)));
        if self.view == View::New {
            self.dirty.job = true;
            self.refresh_job();
        }
    }

    fn update_progress_rows(&mut self) {
        let Some(job) = self.shown_job() else { return };
        let Some(tree) = self.trees.get(&job) else { return };
        let empty = HashSet::new();
        let no_prog = HashMap::new();
        let tv = self.tree_view(job, tree, &empty, &no_prog);
        let ids: Vec<NodeId> = self.progress.get(&job).map(|p| p.keys().copied().collect()).unwrap_or_default();
        let mut parents = HashSet::new();
        for id in &ids {
            if let Some(&i) = self.row_of.get(id) {
                self.rows_model.set_row_data(i, tv.row(*id));
            }
            let mut p = tree.get(*id).and_then(|n| n.parent);
            while let Some(x) = p {
                parents.insert(x);
                p = tree.get(x).and_then(|n| n.parent);
            }
        }
        for id in parents {
            if let Some(&i) = self.row_of.get(&id) {
                self.rows_model.set_row_data(i, tv.row(id));
            }
        }
        if self.tab == 1 {
            let active = tv.flat(|n| n.status == FileStatus::Active, false);
            self.ui().set_active_rows(ModelRc::new(VecModel::from(active)));
        }
    }

    fn refresh_log(&mut self) {
        let Some(job) = self.current else { return };
        let lines: Vec<LogLine> = self
            .logs
            .get(&job)
            .map(|v| {
                v.iter()
                    .rev()
                    .take(1500)
                    .rev()
                    .map(|e| LogLine {
                        time: e.time.format("%H:%M:%S").to_string().into(),
                        text: e.text.clone().into(),
                        level: match e.level {
                            LogLevel::Info => 0,
                            LogLevel::Warn => 1,
                            LogLevel::Error => 2,
                        },
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.ui().set_log(ModelRc::new(VecModel::from(lines)));
    }

    pub fn refresh_accounts(&mut self) {
        let list: Vec<Account> = [ProviderId::GDrive, ProviderId::Dropbox]
            .iter()
            .map(|p| Account {
                id: p.as_str().into(),
                name: p.title().into(),
                badge: view::badge(*p),
                connected: self.accounts.is_connected(*p),
                busy: self.busy_accounts.contains(p),
            })
            .collect();
        self.ui().set_accounts(ModelRc::new(VecModel::from(list)));
    }

    pub fn apply_theme(&mut self) {
        let dark = match self.settings.theme {
            Theme::System => crate::platform::system_dark(),
            Theme::Light => false,
            Theme::Dark => true,
        };
        let ui = self.ui();
        ui.set_dark(dark);
        if let Some(w) = &self.settings_window {
            w.set_dark(dark);
        }
        if let Some(w) = &self.update_window {
            w.set_dark(dark);
        }
        ui.set_services(ModelRc::new(VecModel::from(view::services(None))));
        self.update_speed_text();
    }

    fn toast(&mut self, text: &str) {
        self.ui().set_toast(text.into());
        self.toast_until = Some(Instant::now() + Duration::from_secs(4));
    }

    fn info(&mut self, title: &str, text: &str) {
        let ui = self.ui();
        self.ask = Some(Ask::Info);
        ui.set_ask_title(title.into());
        ui.set_ask_text(text.into());
        ui.set_ask_yes("Понятно".into());
        ui.set_ask_no(SharedString::default());
        ui.set_ask_danger(false);
        ui.set_ask_visible(true);
    }

    // ---------------- действия ----------------

    pub fn new_download(&mut self) {
        self.user_picked = true;
        let ui = self.ui();
        self.new_job = None;
        self.set_view(View::New);
        self.set_new_step(0);
        ui.set_new_error(SharedString::default());
        ui.set_new_dest(self.settings.download_dir.display().to_string().into());
        ui.set_new_make_sub(self.settings.make_subfolder);
        ui.set_new_conflict(self.settings.conflict.index() as i32);
        let mut link = String::new();
        if self.settings.use_clipboard
            && let Some(clip) = crate::platform::clipboard_text()
            && !split_links(&clip).is_empty()
            && split_links(&clip).iter().any(|l| detect(&self.providers, l).is_some())
        {
            link = clip;
        }
        ui.set_new_link(link.clone().into());
        self.update_detected(&link);
    }

    /// Ctrl+V в любом месте окна.
    pub fn paste_anywhere(&mut self) {
        let Some(clip) = crate::platform::clipboard_text() else {
            self.toast("В буфере обмена нет текста.");
            return;
        };
        let links: Vec<String> =
            split_links(&clip).into_iter().filter(|l| detect(&self.providers, l).is_some()).collect();
        if links.is_empty() {
            self.toast("В буфере нет ссылки на Google Drive, Яндекс Диск, Dropbox или Облако Mail.ru.");
            return;
        }
        if links.len() == 1 {
            self.new_download();
            self.ui().set_new_link(links[0].clone().into());
            self.update_detected(&links[0]);
            self.open_links();
        } else {
            self.add_many(links);
        }
    }

    pub fn update_detected(&mut self, text: &str) {
        let ui = self.ui();
        let links = split_links(text);
        let found: Vec<ProviderId> =
            links.iter().filter_map(|l| detect(&self.providers, l)).map(|l| l.provider).collect();
        let on = if found.len() == 1 || (found.len() > 1 && found.iter().all(|p| *p == found[0])) {
            found.first().copied()
        } else {
            None
        };
        ui.set_services(ModelRc::new(VecModel::from(view::services(on))));
        let det = match (links.len(), found.len()) {
            (0, _) => String::new(),
            (1, 1) => String::new(),
            (1, 0) => "Сервис не распознан".into(),
            (n, f) => format!("Ссылок: {n}, распознано: {f}"),
        };
        ui.set_new_detected(det.into());
    }

    pub fn open_links(&mut self) {
        let ui = self.ui();
        let text = ui.get_new_link().to_string();
        let links = split_links(&text);
        ui.set_new_error(SharedString::default());
        if links.is_empty() {
            ui.set_new_error("Вставьте ссылку.".into());
            return;
        }
        // повторное «Открыть» для уже прочитанной ссылки — убираем прежнюю
        if let Some(old) = self.new_job.take()
            && self.jobs.get(&old).is_some_and(|j| matches!(j.state, JobState::Picking | JobState::Reading))
        {
            self.send(Command::Cancel { job: old, with_files: false });
        }
        if links.len() > 1 {
            self.add_many(links);
            return;
        }
        let Some(lr) = detect(&self.providers, &links[0]) else {
            ui.set_new_error(
                "Не понимаю эту ссылку. Поддерживаются Google Drive, Яндекс Диск, Dropbox и Облако Mail.ru.".into(),
            );
            return;
        };
        // та же ссылка уже в очереди — не качаем её дважды в одну папку
        if let Some(id) = self.find_same(&lr) {
            self.toast("Эта ссылка уже в очереди — открываю её.");
            self.select_job(id);
            return;
        }
        self.awaiting_new += 1;
        self.set_new_step(1);
        ui.set_new_reading("Открываю ссылку…".into());
        self.send(Command::AddLink { url: links[0].clone(), start: None });
    }

    /// Загрузка с той же ссылкой, которая ещё не закончена.
    fn find_same(&self, lr: &gydm_core::LinkRef) -> Option<JobId> {
        self.order.iter().copied().find(|id| {
            self.jobs.get(id).is_some_and(|j| {
                j.state != JobState::Done
                    && detect(&self.providers, &j.url)
                        .is_some_and(|o| o.provider == lr.provider && o.key == lr.key && o.base == lr.base)
            })
        })
    }

    /// Несколько ссылок сразу — несколько загрузок со всеми файлами.
    fn add_many(&mut self, links: Vec<String>) {
        let opts = self.default_opts(false);
        let mut n = 0;
        for l in links {
            if detect(&self.providers, &l).is_some_and(|lr| self.find_same(&lr).is_some()) {
                continue;
            }
            n += 1;
            self.send(Command::AddLink { url: l, start: Some(opts.clone()) });
        }
        self.toast(&format!("Добавлено загрузок: {n}. Они скачаются по очереди со всеми файлами."));
        if self.view == View::New {
            let first = self.order.first().copied();
            match first {
                Some(id) => self.select_job(id),
                None => self.set_view(View::Empty),
            }
        }
    }

    fn default_opts(&self, now: bool) -> StartOpts {
        StartOpts {
            dest: self.settings.download_dir.clone(),
            make_sub: self.settings.make_subfolder,
            conflict: self.settings.conflict,
            now,
            ignore_space: false,
        }
    }

    pub fn new_cancel(&mut self) {
        if let Some(id) = self.new_job.take()
            && self.jobs.get(&id).is_some_and(|j| matches!(j.state, JobState::Picking | JobState::Reading))
        {
            self.send(Command::Cancel { job: id, with_files: false });
        }
        if self.current.is_some_and(|c| self.jobs.contains_key(&c)) {
            self.set_view(View::Job);
        } else {
            self.current = None;
            self.pick_default_view();
            if self.view == View::New {
                self.set_view(View::Empty);
            }
        }
    }

    pub fn new_start(&mut self, now: bool) {
        let ui = self.ui();
        let Some(job) = self.new_job else { return };
        let dest = ui.get_new_dest().to_string();
        let dest = dest.trim().trim_matches('"');
        if dest.is_empty() {
            self.info("Куда скачать?", "Укажите папку, куда скачивать.");
            return;
        }
        let conflict = ConflictMode::ALL.get(ui.get_new_conflict() as usize).copied().unwrap_or_default();
        let opts = StartOpts {
            dest: PathBuf::from(dest),
            make_sub: ui.get_new_make_sub(),
            conflict,
            now,
            ignore_space: false,
        };
        // запоминаем последнюю выбранную папку
        if self.settings.download_dir != opts.dest {
            self.settings.download_dir = opts.dest.clone();
            self.save_settings();
        }
        self.send(Command::Start { job, opts });
        if !now {
            // «В очередь» — остаёмся там, где были
            self.toast("Добавлено в очередь.");
        }
    }

    pub fn browse(&mut self, for_settings: bool) {
        let start = if for_settings {
            self.settings_window.as_ref().map(|w| w.get_data().download_dir.to_string()).unwrap_or_default()
        } else {
            self.ui().get_new_dest().to_string()
        };
        let tx = self.ui_tx.clone();
        let ui = self.ui.clone();
        self.rt.spawn(async move {
            let mut d = rfd::AsyncFileDialog::new().set_title("Куда скачать файлы");
            if std::path::Path::new(&start).is_dir() {
                d = d.set_directory(&start);
            }
            let picked = d.pick_folder().await.map(|h| h.path().to_path_buf());
            let _ = tx.send(UiMsg::Folder(picked, for_settings));
            let _ = ui.upgrade_in_event_loop(|_| {});
        });
    }

    fn mirror(&mut self) -> Option<(JobId, &mut JobTree)> {
        let job = self.shown_job()?;
        let t = self.trees.get_mut(&job)?;
        Some((job, t))
    }

    /// Галочки поменялись. При выборе файлов новой загрузки — сразу в движок; у начатой
    /// загрузки — ждём кнопку «Скачать отмеченные», чтобы ничего не начало качаться само.
    fn push_selection(&mut self) {
        let staged = self.view == View::Job;
        if let Some((job, t)) = self.mirror() {
            let sel = t.selection();
            if staged {
                let same =
                    self.confirmed.get(&job).is_some_and(|c| c.len() == sel.len() && sel.iter().all(|n| c.contains(n)));
                if same {
                    self.drafts.remove(&job);
                } else {
                    self.drafts.insert(job);
                }
            } else {
                self.send(Command::SetSelection { job, selected: sel });
            }
        }
        self.dirty.rows = true;
        self.dirty.job = true;
    }

    /// «Скачать отмеченные» / «Применить».
    pub fn apply_selection(&mut self) {
        let Some(job) = self.current else { return };
        let Some(t) = self.trees.get(&job) else { return };
        let sel = t.selection();
        self.confirmed.insert(job, sel.iter().copied().collect());
        self.drafts.remove(&job);
        self.send(Command::SetSelection { job, selected: sel });
        // загрузка на паузе — отмеченное тоже надо продолжить
        if self.jobs.get(&job).is_some_and(|j| j.state == JobState::Paused) {
            self.send(Command::Resume { job });
        }
        self.dirty.rows = true;
        self.dirty.job = true;
    }

    /// «Сбросить»: вернуть галочки, как в движке.
    pub fn reset_selection(&mut self) {
        let Some(job) = self.current else { return };
        let conf = self.confirmed.get(&job).cloned().unwrap_or_default();
        if let Some(t) = self.trees.get_mut(&job) {
            for n in t.nodes.iter_mut().filter(|n| n.is_file()) {
                n.selected = conf.contains(&n.id);
            }
        }
        self.drafts.remove(&job);
        self.dirty.rows = true;
        self.dirty.job = true;
    }

    /// Строка над деревом: что изменится после подтверждения.
    fn pending_text(&self, job: JobId) -> (String, bool) {
        if self.view != View::Job || !self.drafts.contains(&job) {
            return (String::new(), false);
        }
        let (Some(t), Some(conf)) = (self.trees.get(&job), self.confirmed.get(&job)) else {
            return (String::new(), false);
        };
        let (mut add, mut add_bytes, mut del) = (0usize, 0u64, 0usize);
        for n in t.files() {
            let was = conf.contains(&n.id);
            if n.selected && !was && !n.status.is_finished() {
                add += 1;
                add_bytes += n.size.unwrap_or(0).saturating_sub(n.done);
            } else if !n.selected && was && !n.status.is_finished() {
                del += 1;
            }
        }
        let mut parts = Vec::new();
        if add > 0 {
            parts.push(format!("Отмечено ещё {} ({})", fmt::files(add), fmt::size(add_bytes)));
        }
        if del > 0 {
            parts.push(format!("снято {}", fmt::files(del)));
        }
        if parts.is_empty() {
            return (String::new(), false);
        }
        let s = parts.join(", ");
        let mut ch = s.chars();
        let s = ch.next().map(|c| c.to_uppercase().collect::<String>() + ch.as_str()).unwrap_or_default();
        (s, add > 0)
    }

    pub fn toggle_row(&mut self, i: usize, shift: bool) {
        let Some(&node) = self.rows.get(i) else { return };
        let last = self.last_click;
        let Some((_, t)) = self.mirror() else { return };
        let v = !matches!(t.check_of(node), gydm_core::tree::Check::On);
        match (shift, last) {
            (true, Some(prev)) => {
                t.set_between(prev, node, v);
            }
            _ => {
                t.set_checked(node, v);
            }
        }
        self.last_click = Some(node);
        self.push_selection();
    }

    pub fn expand_row(&mut self, i: usize) {
        let Some(&node) = self.rows.get(i) else { return };
        let Some(job) = self.shown_job() else { return };
        let e = self.expanded.entry(job).or_default();
        if !e.remove(&node) {
            e.insert(node);
        }
        self.dirty.rows = true;
    }

    pub fn tool(&mut self, t: &str) {
        let Some((_, tree)) = self.mirror() else { return };
        match t {
            "all" => {
                tree.set_all(true);
            }
            "none" => {
                tree.set_all(false);
            }
            "invert" => {
                tree.invert();
            }
            "even" => {
                tree.parity(0);
            }
            "odd" => {
                tree.parity(1);
            }
            _ => return,
        }
        self.push_selection();
    }

    pub fn filter_ext(&mut self, label: &str) {
        let Some((_, tree)) = self.mirror() else { return };
        if label == "Все типы" {
            tree.set_all(true);
        } else {
            let ext = label.trim_start_matches('.').split(' ').next().unwrap_or("");
            tree.only_extension(ext);
        }
        self.push_selection();
    }

    pub fn apply_mask(&mut self, mask: &str) {
        if mask.trim().is_empty() {
            return;
        }
        let Some((_, tree)) = self.mirror() else { return };
        let changed = tree.only_mask(mask);
        let n = tree.totals().files;
        self.push_selection();
        if !changed.is_empty() || n == 0 {
            self.toast(&format!("Под маску «{mask}» подходит {}", fmt::files(n)));
        }
    }

    pub fn search_changed(&mut self, s: &str) {
        self.search = s.to_string();
        self.dirty.rows = true;
    }

    pub fn tab_changed(&mut self, t: i32) {
        self.tab = t;
        if t == 3 {
            self.dirty.log = true;
        }
        self.dirty.rows = true;
    }

    pub fn pause_resume(&mut self) {
        let Some(job) = self.current else { return };
        let Some(s) = self.jobs.get(&job) else { return };
        match s.state {
            JobState::Running | JobState::Queued => self.send(Command::Pause { job }),
            JobState::Error => self.send(Command::Retry { job, node: None }),
            JobState::Paused | JobState::Done => self.send(Command::Resume { job }),
            _ => {}
        }
    }

    pub fn job_action(&mut self, job: JobId, a: &str) {
        let Some(s) = self.jobs.get(&job).cloned() else { return };
        match a {
            "pause" => match s.state {
                JobState::Running | JobState::Queued => self.send(Command::Pause { job }),
                JobState::Error => self.send(Command::Retry { job, node: None }),
                _ => self.send(Command::Resume { job }),
            },
            "now" => self.send(Command::StartNow { job }),
            "retry" => self.send(Command::Retry { job, node: None }),
            "refresh" => self.send(Command::Refresh { job }),
            "folder" => {
                if !crate::platform::open_folder(&s.dir) {
                    self.toast("Такой папки пока нет.");
                }
            }
            "copy" => {
                if crate::platform::set_clipboard(&s.url) {
                    self.toast("Ссылка скопирована.");
                }
            }
            "delete" | "delete-files" => {
                let with_files = a == "delete-files";
                let ui = self.ui();
                self.ask = Some(Ask::Delete { job, with_files });
                if with_files {
                    ui.set_ask_title("Удалить вместе с файлами?".into());
                    ui.set_ask_text(
                        format!(
                            "Загрузка «{}» и скачанные файлы в {} будут удалены. Это нельзя отменить.",
                            s.name,
                            s.dir.display()
                        )
                        .into(),
                    );
                    ui.set_ask_yes("Удалить с файлами".into());
                    ui.set_ask_danger(true);
                } else {
                    ui.set_ask_title("Удалить загрузку?".into());
                    ui.set_ask_text(
                        format!("«{}» пропадёт из списка. Скачанные файлы останутся в папке.", s.name).into(),
                    );
                    ui.set_ask_yes("Удалить".into());
                    ui.set_ask_danger(false);
                }
                ui.set_ask_no("Отмена".into());
                ui.set_ask_visible(true);
            }
            _ => {}
        }
    }

    pub fn more(&mut self, a: &str) {
        if let Some(job) = self.current {
            self.job_action(job, a);
        }
    }

    pub fn move_job(&mut self, job: JobId, to: usize) {
        // в боковой панели готовые не показаны в очереди: переводим место в общий порядок
        let queue: Vec<JobId> = self
            .order
            .iter()
            .copied()
            .filter(|id| self.jobs.get(id).is_some_and(|j| j.state != JobState::Done))
            .collect();
        let Some(&target) = queue.get(to) else { return };
        let pos = self.order.iter().position(|x| *x == target).unwrap_or(to);
        self.send(Command::Move { job, to: pos });
    }

    pub fn retry(&mut self, node: Option<NodeId>) {
        if let Some(job) = self.current {
            self.send(Command::Retry { job, node });
        }
    }

    pub fn open_file(&mut self, node: NodeId) {
        let Some(job) = self.current else { return };
        let (Some(s), Some(t)) = (self.jobs.get(&job), self.trees.get(&job)) else { return };
        let p = t.local_path(&s.dir, node);
        if !crate::platform::reveal(&p) {
            self.toast("Файла пока нет на диске.");
        }
    }

    pub fn copy_log(&mut self) {
        let Some(job) = self.current else { return };
        let text: String = self
            .logs
            .get(&job)
            .map(|v| v.iter().map(|e| format!("[{}] {}\n", e.time.format("%d.%m %H:%M:%S"), e.text)).collect())
            .unwrap_or_default();
        if crate::platform::set_clipboard(&text) {
            self.toast("Журнал скопирован.");
        }
    }

    pub fn copy_link(&mut self) {
        if let Some(job) = self.current {
            self.job_action(job, "copy");
        }
    }

    pub fn open_folder(&mut self) {
        if let Some(job) = self.current {
            self.job_action(job, "folder");
        }
    }

    pub fn clear_done(&mut self) {
        let n = self.jobs.values().filter(|j| j.state == JobState::Done).count();
        if n == 0 {
            return;
        }
        let ui = self.ui();
        self.ask = Some(Ask::ClearDone);
        ui.set_ask_title("Очистить список готовых?".into());
        ui.set_ask_text(
            format!("Из списка уберутся готовые загрузки: {n}. Скачанные файлы останутся на диске.").into(),
        );
        ui.set_ask_yes("Очистить".into());
        ui.set_ask_no("Отмена".into());
        ui.set_ask_danger(true);
        ui.set_ask_visible(true);
    }

    /// Боковую панель раздвинули или сузили.
    pub fn sidebar_resized(&mut self, w: f32) {
        let w = gydm_core::settings::sidebar_width(w.round().max(0.0) as u32);
        if w != self.settings.sidebar_width {
            self.settings.sidebar_width = w;
            if let Err(e) = self.settings.save(&self.paths.settings) {
                tracing::warn!("настройки не сохранились: {e}");
            }
        }
        self.ui().set_sidebar_width(w as f32);
    }

    pub fn account(&mut self, id: &str, connect: bool) {
        let Some(p) = ProviderId::from_code(id) else { return };
        if !connect {
            let ui = self.ui();
            self.ask = Some(Ask::Disconnect(p));
            ui.set_ask_title(format!("Отключить {}?", p.title()).into());
            ui.set_ask_text(
                "Токен будет удалён из диспетчера учётных данных. Подключить снова можно в любой момент.".into(),
            );
            ui.set_ask_yes("Отключить".into());
            ui.set_ask_no("Отмена".into());
            ui.set_ask_danger(true);
            ui.set_ask_visible(true);
            return;
        }
        if self.busy_accounts.remove(&p) {
            // «отменить» у зависшего входа: браузер не вернулся (например, Dropbox отказал)
            if let Some(h) = self.logins.remove(&p) {
                h.abort();
            }
            self.refresh_accounts();
            self.toast(&format!("{}: вход отменён.", p.title()));
            return;
        }
        self.busy_accounts.insert(p);
        self.refresh_accounts();
        let acc = self.accounts.clone();
        let tx = self.ui_tx.clone();
        let ui = self.ui.clone();
        let h = self.rt.spawn(async move {
            let r = acc.connect(p).await;
            let _ = tx.send(UiMsg::AccountDone(p, r));
            let _ = ui.upgrade_in_event_loop(|_| {});
        });
        self.logins.insert(p, h.abort_handle());
    }

    /// Адрес возврата для приложения Dropbox — в буфер обмена (из настроек).
    pub fn copy_dropbox_redirect(&mut self) {
        if crate::platform::set_clipboard(&crate::accounts::dropbox_redirect()) {
            self.toast("Адрес скопирован.");
        }
    }

    pub fn ask_answer(&mut self, yes: bool) {
        self.ui().set_ask_visible(false);
        let Some(a) = self.ask.take() else { return };
        if !yes {
            return;
        }
        match a {
            Ask::LowSpace { job, mut opts } => {
                opts.ignore_space = true;
                self.send(Command::Start { job, opts });
            }
            Ask::Delete { job, with_files } => self.send(Command::Cancel { job, with_files }),
            Ask::Close => {
                self.close_now = true;
                let _ = self.ui().hide();
                let _ = slint::quit_event_loop();
            }
            Ask::Disconnect(p) => {
                let acc = self.accounts.clone();
                let tx = self.ui_tx.clone();
                self.rt.spawn(async move {
                    acc.disconnect(p).await;
                    let _ = tx.send(UiMsg::AccountGone(p));
                });
            }
            Ask::ClearDone => self.send(Command::ClearDone),
            Ask::Info => {}
        }
    }

    /// Крестик: спрятать окно в трей, если так настроено. true — спрятали.
    pub fn hide_to_tray(&mut self) -> bool {
        if self.close_now || !self.tray_available || !self.settings.close_to_tray {
            return false;
        }
        tracing::info!("окно спрятано в трей");
        if !self.settings.tray_hint_shown {
            self.settings.tray_hint_shown = true;
            if let Err(e) = self.settings.save(&self.paths.settings) {
                tracing::warn!("настройки не сохранились: {e}");
            }
            crate::platform::notify(
                "GYDM работает в трее",
                "Загрузки продолжаются. Открыть окно или выйти — через значок GYDM в трее.",
                None,
            );
        }
        true
    }

    /// Показать окно (из трея или при повторном запуске программы).
    pub fn show_window(&mut self) {
        let ui = self.ui();
        let _ = ui.show();
        ui.window().set_minimized(false);
    }

    /// Выход из меню трея: без вопросов, недокачанное продолжится при следующем запуске.
    pub fn quit(&mut self) {
        tracing::info!("выход из трея");
        self.close_now = true;
        self.close_update_window();
        if let Some(w) = &self.settings_window {
            let _ = w.hide();
        }
        let _ = self.ui().hide();
        let _ = slint::quit_event_loop();
    }

    pub fn tray_action(&mut self, a: crate::tray::TrayAction) {
        use crate::tray::TrayAction;
        match a {
            TrayAction::Show => self.show_window(),
            TrayAction::Quit => self.quit(),
            TrayAction::PauseAll => {
                let ids: Vec<JobId> = self
                    .jobs
                    .values()
                    .filter(|j| matches!(j.state, JobState::Running | JobState::Queued))
                    .map(|j| j.id)
                    .collect();
                for job in ids {
                    self.send(Command::Pause { job });
                }
            }
            TrayAction::ResumeAll => {
                let ids: Vec<JobId> =
                    self.jobs.values().filter(|j| j.state == JobState::Paused).map(|j| j.id).collect();
                for job in ids {
                    self.send(Command::Resume { job });
                }
            }
        }
    }

    /// Подпись значка и пункт «Пауза всех» / «Продолжить все».
    pub fn tray_state(&self) -> crate::tray::TrayState {
        let active = self.jobs.values().any(|j| matches!(j.state, JobState::Running | JobState::Queued));
        let paused = self.jobs.values().any(|j| j.state == JobState::Paused);
        let running: Vec<&JobSummary> = self.jobs.values().filter(|j| j.state == JobState::Running).collect();
        let tooltip = if running.is_empty() {
            "GYDM — загрузчик".to_string()
        } else {
            let (d, t) = running.iter().fold((0u64, 0u64), |a, j| (a.0 + j.done, a.1 + j.total));
            let p = if t == 0 { 0.0 } else { d as f64 * 100.0 / t as f64 };
            let sp = if self.speed > 0.0 { format!(" · {}", fmt::speed(self.speed)) } else { String::new() };
            format!("GYDM — {:.0}%{sp}", p.floor())
        };
        crate::tray::TrayState { tooltip, resume: !active && paused, pause_enabled: active || paused }
    }

    /// Закрытие окна: если идёт работа — спросить.
    pub fn close_requested(&mut self) -> bool {
        if self.close_now {
            return true;
        }
        let busy = self.jobs.values().any(|j| matches!(j.state, JobState::Running | JobState::Reading));
        if !busy {
            return true;
        }
        let ui = self.ui();
        self.ask = Some(Ask::Close);
        ui.set_ask_title("Идёт работа".into());
        ui.set_ask_text("Остановить и закрыть? Недокачанное продолжится при следующем запуске с того же места.".into());
        ui.set_ask_yes("Закрыть".into());
        ui.set_ask_no("Не закрывать".into());
        ui.set_ask_danger(false);
        ui.set_ask_visible(true);
        false
    }

    // ---------------- настройки ----------------

    fn save_settings(&self) {
        if let Err(e) = self.settings.save(&self.paths.settings) {
            tracing::warn!("настройки не сохранились: {e}");
        }
        self.send(Command::SetSettings(Box::new(self.settings.clone())));
    }

    pub fn open_settings(this: &Shared) {
        let mut c = this.borrow_mut();
        if let Some(w) = &c.settings_window {
            let _ = w.show();
            return;
        }
        let Ok(w) = SettingsWindow::new() else { return };
        let weak = Rc::downgrade(this);
        w.set_macos(cfg!(target_os = "macos"));
        w.set_data(settings_data(&c.settings));
        w.set_data_dir(c.paths.dir.display().to_string().into());
        w.set_font(crate::platform::ui_font().into());
        w.set_dark(c.ui().get_dark());
        w.set_version(update::current_version().into());
        w.set_update_status(c.update_status.clone().into());
        w.set_update_busy(c.upd == Upd::Checking);
        w.on_check_update({
            let weak = weak.clone();
            move || {
                if let Some(c) = weak.upgrade() {
                    c.borrow_mut().check_update(true);
                }
            }
        });
        w.on_save({
            let weak = weak.clone();
            move |d| {
                if let Some(c) = weak.upgrade() {
                    c.borrow_mut().settings_saved(d);
                }
            }
        });
        w.on_cancel({
            let weak = weak.clone();
            move || {
                if let Some(c) = weak.upgrade()
                    && let Some(w) = c.borrow_mut().settings_window.take()
                {
                    let _ = w.hide();
                }
            }
        });
        w.on_browse({
            let weak = weak.clone();
            move || {
                if let Some(c) = weak.upgrade() {
                    c.borrow_mut().browse(true);
                }
            }
        });
        w.set_dropbox_redirect(crate::accounts::dropbox_redirect().into());
        w.on_copy_dropbox_redirect({
            let weak = weak.clone();
            move || {
                if let Some(c) = weak.upgrade() {
                    c.borrow_mut().copy_dropbox_redirect();
                }
            }
        });
        w.on_open_data_dir({
            let weak = weak.clone();
            move || {
                if let Some(c) = weak.upgrade() {
                    crate::platform::open_folder(&c.borrow().paths.dir);
                }
            }
        });
        let _ = w.show();
        c.settings_window = Some(w);
    }

    fn settings_saved(&mut self, d: SettingsData) {
        let s = &mut self.settings;
        s.download_dir = PathBuf::from(d.download_dir.trim());
        s.make_subfolder = d.make_subfolder;
        s.conflict = ConflictMode::ALL.get(d.conflict as usize).copied().unwrap_or_default();
        s.files_at_once = d.files_at_once.clamp(1, 4) as u32;
        s.jobs_at_once = d.jobs_at_once.clamp(1, 4) as u32;
        s.threads_per_file = d.threads_per_file.clamp(1, 16) as u32;
        let autostart_changed = s.autostart != d.autostart;
        s.autostart = d.autostart;
        s.close_to_tray = d.close_to_tray;
        s.update_check = d.update_check;
        s.update_auto = d.update_auto && d.update_check;
        let mb: f64 = d.speed_limit_mb.trim().replace(',', ".").parse().unwrap_or(0.0);
        s.speed_limit_kb = (mb.max(0.0) * 1024.0).round() as u64;
        s.resume_on_start = d.resume_on_start;
        s.use_clipboard = d.use_clipboard;
        s.notify = d.notify;
        s.prevent_sleep = d.prevent_sleep;
        s.verify_hash = d.verify_hash;
        s.unpack_zip = d.unpack_zip;
        s.theme = match d.theme {
            1 => Theme::Light,
            2 => Theme::Dark,
            _ => Theme::System,
        };
        s.proxy = d.proxy.trim().to_string();
        s.google_client_id = d.google_client_id.trim().to_string();
        s.google_client_secret = d.google_client_secret.trim().to_string();
        s.dropbox_app_key = d.dropbox_app_key.trim().to_string();
        self.accounts.set_keys(Keys::from_settings(&self.settings));
        if autostart_changed && let Err(e) = crate::platform::set_autostart(self.settings.autostart) {
            self.info("Автозапуск", &format!("Не получилось изменить запуск вместе с Windows: {e}"));
        }
        self.save_settings();
        self.apply_theme();
        if let Some(w) = self.settings_window.take() {
            let _ = w.hide();
        }
        self.toast("Настройки сохранены.");
    }

    // ---------------- обновления ----------------

    fn set_update_status(&mut self, text: String) {
        self.update_status = text;
        if let Some(w) = &self.settings_window {
            w.set_update_status(self.update_status.clone().into());
            w.set_update_busy(self.upd == Upd::Checking);
        }
    }

    /// Проверить, нет ли новой версии. `manual` — нажали «Проверить сейчас».
    pub fn check_update(&mut self, manual: bool) {
        if cfg!(target_os = "macos") {
            return;
        }
        if matches!(self.upd, Upd::Checking | Upd::Downloading) {
            return;
        }
        if let Upd::Ready(_) = self.upd {
            self.show_update_window();
            return;
        }
        self.upd = Upd::Checking;
        if manual {
            self.set_update_status("Проверяю…".into());
        }
        let http = gydm_core::http::client(&self.settings);
        let tx = self.ui_tx.clone();
        let ui = self.ui.clone();
        let api = std::env::var("GYDM_UPDATE_API").unwrap_or_else(|_| update::API.to_string());
        self.rt.spawn(async move {
            let result = update::latest(&http, &api).await.map_err(|e| e.to_string());
            let _ = tx.send(UiMsg::UpdateChecked { manual, result });
            let _ = ui.upgrade_in_event_loop(|_| {});
        });
    }

    fn update_checked(&mut self, manual: bool, result: Result<Release, String>) {
        self.upd = Upd::Idle;
        let cur = update::current_version();
        match result {
            Ok(r) if update::is_newer(&r.version, &cur) => {
                tracing::info!("вышла версия {} (сейчас {cur})", r.version);
                self.set_update_status(format!("Вышла версия {}.", r.version));
                if !manual && r.version == self.settings.update_skip {
                    tracing::info!("версию {} попросили пропустить", r.version);
                    return;
                }
                self.release = Some(r);
                self.show_update_window();
                if self.settings.update_auto && !manual {
                    self.update_now();
                }
            }
            Ok(r) => {
                tracing::info!("обновлений нет: на сайте {}, сейчас {cur}", r.version);
                self.set_update_status(format!("Стоит последняя версия ({cur})."));
            }
            Err(e) => {
                tracing::warn!("обновления не проверились: {e}");
                self.set_update_status(if manual {
                    format!("Не получилось проверить: {e}")
                } else {
                    String::new()
                });
            }
        }
    }

    fn show_update_window(&mut self) {
        let Some(r) = self.release.clone() else { return };
        if let Some(w) = &self.update_window {
            let _ = w.show();
            return;
        }
        let Ok(w) = UpdateWindow::new() else { return };
        w.set_font(crate::platform::ui_font().into());
        w.set_dark(self.ui().get_dark());
        w.set_version(r.version.clone().into());
        w.set_current(update::current_version().into());
        w.set_notes(r.notes.clone().into());
        w.set_stage(match &self.upd {
            Upd::Downloading => 1,
            Upd::Ready(_) => 2,
            Upd::Failed => 3,
            _ => 0,
        });
        let weak = self.self_weak();
        w.on_update_now({
            let weak = weak.clone();
            move || {
                if let Some(c) = weak.upgrade() {
                    c.borrow_mut().update_now();
                }
            }
        });
        w.on_later({
            let weak = weak.clone();
            move || {
                if let Some(c) = weak.upgrade() {
                    c.borrow_mut().update_later();
                }
            }
        });
        w.on_skip({
            let weak = weak.clone();
            move || {
                if let Some(c) = weak.upgrade() {
                    let mut c = c.borrow_mut();
                    if let Some(r) = &c.release {
                        c.settings.update_skip = r.version.clone();
                        c.save_settings();
                    }
                    c.close_update_window();
                    c.toast("Эту версию больше не предлагаю. Проверить можно в настройках.");
                }
            }
        });
        w.on_open_page({
            let weak = weak.clone();
            move || {
                if let Some(c) = weak.upgrade()
                    && let Some(r) = &c.borrow().release
                {
                    crate::platform::open_url(&r.page);
                }
            }
        });
        let _ = w.show();
        self.update_window = Some(w);
    }

    fn close_update_window(&mut self) {
        if let Some(w) = self.update_window.take() {
            let _ = w.hide();
        }
    }

    fn update_later(&mut self) {
        if let Upd::Ready(_) = self.upd {
            self.install_on_exit = true;
            self.toast("Обновление поставится, когда закроете программу.");
        }
        self.close_update_window();
    }

    /// «Обновить сейчас» (или «Установить сейчас», если уже скачано).
    pub fn update_now(&mut self) {
        match &self.upd {
            Upd::Ready(p) => {
                let p = p.clone();
                self.install(p, true);
                return;
            }
            Upd::Downloading | Upd::Checking => return,
            _ => {}
        }
        let Some(r) = self.release.clone() else { return };
        let exe = std::env::current_exe().unwrap_or_default();
        let kind = update::install_kind(&exe);
        let url = match kind {
            InstallKind::Installed => r.setup_url.clone(),
            InstallKind::Portable => r.portable_url.clone(),
        };
        let Some(url) = url else {
            self.upd = Upd::Failed;
            if let Some(w) = &self.update_window {
                w.set_stage(3);
                w.set_status("В выпуске нет нужного файла. Скачайте обновление со страницы выпуска.".into());
            }
            return;
        };
        let name = url.rsplit('/').next().unwrap_or("update.bin").to_string();
        let dest = self.paths.dir.join("updates").join(name);
        self.upd = Upd::Downloading;
        if let Some(w) = &self.update_window {
            w.set_stage(1);
            w.set_pct(0.0);
            w.set_status("Скачиваю обновление…".into());
        }
        let http = gydm_core::http::client(&self.settings);
        let tx = self.ui_tx.clone();
        let ui = self.ui.clone();
        self.rt.spawn(async move {
            let tx2 = tx.clone();
            let ui2 = ui.clone();
            let mut last = Instant::now();
            let r = update::download(&http, &url, &dest, move |got, total| {
                if last.elapsed() >= Duration::from_millis(200) {
                    last = Instant::now();
                    let _ = tx2.send(UiMsg::UpdateProgress(got, total));
                    let _ = ui2.upgrade_in_event_loop(|_| {});
                }
            })
            .await
            .map(|_| dest)
            .map_err(|e| e.to_string());
            let _ = tx.send(UiMsg::UpdateDownloaded(r));
            let _ = ui.upgrade_in_event_loop(|_| {});
        });
    }

    fn update_downloaded(&mut self, r: Result<PathBuf, String>) {
        match r {
            Ok(p) => {
                tracing::info!("обновление скачано: {}", p.display());
                self.upd = Upd::Ready(p.clone());
                let busy = self.busy();
                if let Some(w) = &self.update_window {
                    w.set_stage(2);
                    w.set_pct(100.0);
                    w.set_status(
                        if busy && self.settings.update_auto {
                            "Скачано. Поставлю, как только закончится скачивание, — или нажмите «Установить сейчас»."
                        } else {
                            "Скачано. Программа закроется, обновится и откроется снова."
                        }
                        .into(),
                    );
                }
                if !busy || !self.settings.update_auto {
                    self.install(p, true);
                }
            }
            Err(e) => {
                tracing::warn!("обновление не скачалось: {e}");
                self.upd = Upd::Failed;
                if let Some(w) = &self.update_window {
                    w.set_stage(3);
                    w.set_status(format!("Не получилось скачать обновление: {e}").into());
                }
            }
        }
    }

    /// Обновление без вопросов: ставим, когда ничего не качается.
    fn maybe_auto_install(&mut self) {
        if !self.settings.update_auto || self.close_now {
            return;
        }
        if let Upd::Ready(p) = &self.upd
            && !self.busy()
        {
            let p = p.clone();
            self.install(p, true);
        }
    }

    fn busy(&self) -> bool {
        self.jobs.values().any(|j| matches!(j.state, JobState::Running | JobState::Reading))
    }

    /// Закрыть программу и поставить обновление (сам запуск — после остановки движка).
    fn install(&mut self, path: PathBuf, relaunch: bool) {
        let is_zip = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip"));
        self.on_exit = Some(if is_zip {
            ExitAction::Portable { zip: path, relaunch }
        } else {
            ExitAction::Installer { path, relaunch }
        });
        tracing::info!("закрываюсь для обновления");
        self.close_now = true;
        self.close_update_window();
        let _ = self.ui().hide();
        let _ = slint::quit_event_loop();
    }

    /// Окно закрывают обычным способом: отложенное обновление ставим без перезапуска.
    pub fn exit_action(&mut self) -> Option<ExitAction> {
        if self.on_exit.is_none()
            && self.install_on_exit
            && let Upd::Ready(p) = &self.upd
        {
            let p = p.clone();
            let is_zip = p.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip"));
            self.on_exit = Some(if is_zip {
                ExitAction::Portable { zip: p, relaunch: false }
            } else {
                ExitAction::Installer { path: p, relaunch: false }
            });
        }
        self.on_exit.take()
    }

    fn self_weak(&self) -> std::rc::Weak<RefCell<Controller>> {
        self.me.clone()
    }

    pub fn is_empty_view(&self) -> bool {
        self.view == View::Empty && self.jobs.is_empty()
    }

    /// При запуске: в буфере подходящая ссылка, а очередь пуста — сразу «Новая загрузка».
    pub fn new_download_if_clipboard(&mut self) {
        let Some(clip) = crate::platform::clipboard_text() else { return };
        if split_links(&clip).iter().any(|l| detect(&self.providers, l).is_some()) {
            self.new_download();
        }
    }

    /// Кнопка «Вставить» в окне новой загрузки.
    pub fn paste_into_new(&mut self) {
        match crate::platform::clipboard_text() {
            Some(t) => {
                self.ui().set_new_link(t.clone().into());
                self.update_detected(&t);
            }
            None => self.toast("В буфере обмена нет текста."),
        }
    }

    pub fn row_count(&self) -> usize {
        self.rows_model.row_count()
    }
}

pub fn settings_data(s: &Settings) -> SettingsData {
    SettingsData {
        download_dir: s.download_dir.display().to_string().into(),
        make_subfolder: s.make_subfolder,
        conflict: s.conflict.index() as i32,
        files_at_once: s.files_at_once as i32,
        jobs_at_once: s.jobs_at_once as i32,
        threads_per_file: s.threads_per_file as i32,
        speed_limit_mb: if s.speed_limit_kb == 0 {
            "0".into()
        } else {
            fmt::number(s.speed_limit_kb as f64 / 1024.0, 1).replace('\u{a0}', "").into()
        },
        resume_on_start: s.resume_on_start,
        use_clipboard: s.use_clipboard,
        notify: s.notify,
        prevent_sleep: s.prevent_sleep,
        verify_hash: s.verify_hash,
        unpack_zip: s.unpack_zip,
        theme: match s.theme {
            Theme::System => 0,
            Theme::Light => 1,
            Theme::Dark => 2,
        },
        proxy: s.proxy.clone().into(),
        google_client_id: s.google_client_id.clone().into(),
        google_client_secret: s.google_client_secret.clone().into(),
        dropbox_app_key: s.dropbox_app_key.clone().into(),
        autostart: s.autostart,
        close_to_tray: s.close_to_tray,
        update_check: s.update_check,
        update_auto: s.update_auto,
    }
}

/// Загрузку уже начали (не выбор файлов и не чтение ссылки).
fn started(s: JobState) -> bool {
    !matches!(s, JobState::Picking | JobState::Reading)
}

//! Очередь отправок. В работе у каждого задания свой владелец, путь и
//! идентификатор попытки. В файл очереди не попадают ни токены, ни href.
use super::*;
use crate::UploadRow;
use gydm_providers::yandex::disk::UploadPhase;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
struct Source {
    uid: String,
    folder: String,
    local: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    slots: usize,
    pending: Vec<Source>,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Status {
    #[default]
    Waiting,
    Running,
    Paused,
    Failed,
    Done,
    Cancelled,
}

struct Worker {
    run: u64,
    pause: watch::Sender<bool>,
    abort: AbortHandle,
}

#[derive(Default)]
pub(in crate::controller) struct Progress {
    name: String,
    sent: u64,
    size: u64,
    count: usize,
    phase: UploadPhase,
}

struct Job {
    id: i32,
    source: Source,
    login: String,
    worker: Option<Worker>,
    status: Status,
    progress: Progress,
    folder_ready: bool,
    sample: Option<(Instant, u64)>,
    speed: f64,
    message: String,
}

impl Job {
    fn pending(&self) -> bool {
        !matches!(self.status, Status::Done | Status::Cancelled)
    }

    fn update(&mut self, next: Progress) {
        let now = Instant::now();
        if next.phase != UploadPhase::Sending || next.sent < self.progress.sent || next.name != self.progress.name {
            self.sample = None;
            self.speed = 0.;
        }
        if next.phase == UploadPhase::Sending {
            let (when, bytes) = *self.sample.get_or_insert((now, next.sent));
            let elapsed = now.duration_since(when).as_secs_f64();
            if elapsed >= 0.5 && (next.sent > bytes || elapsed >= 3.) {
                let rate = next.sent.saturating_sub(bytes) as f64 / elapsed;
                self.speed = if self.speed == 0. || rate == 0. { rate } else { self.speed * 0.6 + rate * 0.4 };
                self.sample = Some((now, next.sent));
            }
        }
        self.progress = next;
    }

    fn title(&self) -> &str {
        self.source.local.file_name().and_then(|s| s.to_str()).unwrap_or("Файл")
    }

    fn destination(&self) -> String {
        if self.folder_ready {
            format!("{}/{}", self.source.folder.trim_end_matches('/'), self.title())
        } else {
            self.source.folder.clone()
        }
    }

    fn affects(&self, path: &str) -> bool {
        path == self.source.folder
            || self.folder_ready
                && path.strip_prefix(&self.destination()).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }

    fn detail(&self) -> String {
        let p = &self.progress;
        let bytes = || format!("{} из {}", fmt::size(p.sent), fmt::size(p.size));
        match self.status {
            Status::Waiting => "В очереди".into(),
            Status::Paused if self.worker.is_none() => "На паузе · при запуске отправка начнётся заново".into(),
            Status::Paused if p.size > 0 => format!("На паузе · {}", bytes()),
            Status::Paused => "На паузе".into(),
            Status::Cancelled => "Отменено".into(),
            Status::Done | Status::Failed => self.message.clone(),
            Status::Running => match p.phase {
                UploadPhase::Prepare => "Подготовка…".into(),
                UploadPhase::Folder => "Создание папки на Диске…".into(),
                UploadPhase::FolderReady => "Читаю содержимое папки…".into(),
                UploadPhase::Link => "Получаю ссылку на загрузку…".into(),
                UploadPhase::Renew => "Обновляю ссылку и повторяю отправку…".into(),
                UploadPhase::Connect => "Подключаюсь к серверу загрузки…".into(),
                UploadPhase::Confirm => "Файл отправлен · жду подтверждения Диска…".into(),
                UploadPhase::Complete => "Загружено".into(),
                UploadPhase::Sending if self.speed > 0. => format!(
                    "{} · {} · осталось {}",
                    bytes(),
                    fmt::speed(self.speed),
                    fmt::eta(p.size.saturating_sub(p.sent), self.speed)
                ),
                UploadPhase::Sending => format!("Передача · {}", bytes()),
            },
        }
    }

    fn percent(&self) -> f32 {
        if self.status == Status::Done {
            100.
        } else if self.progress.size == 0 {
            0.
        } else {
            100. * self.progress.sent as f32 / self.progress.size as f32
        }
    }

    fn row(&self) -> UploadRow {
        let mut destination =
            format!("{}  ·  Яндекс Диск {}", self.login, self.destination().trim_start_matches("disk:"));
        if !self.progress.name.is_empty() && self.progress.name != self.title() {
            destination.push_str(&format!(
                "  ·  {}  ·  готово {}",
                self.progress.name,
                fmt::files(self.progress.count)
            ));
        }
        UploadRow {
            key: self.id,
            title: self.title().into(),
            destination: destination.into(),
            info: self.detail().into(),
            percent: self.percent(),
            active: matches!(self.status, Status::Running | Status::Waiting),
            paused: self.status == Status::Paused,
            failed: self.status == Status::Failed,
            done: self.status == Status::Done,
        }
    }
}

#[derive(Default)]
pub(super) struct Queue {
    jobs: Vec<Job>,
    rows: Rc<VecModel<UploadRow>>,
    slots: usize,
    next_id: i32,
    next_run: u64,
    changed: bool,
    refresh: Option<(String, String, Instant)>,
}

impl Queue {
    pub(super) fn busy(&self) -> bool {
        self.jobs.iter().any(|j| j.worker.is_some() || j.status == Status::Waiting)
    }

    pub(super) fn using(&self, uid: &str) -> bool {
        self.jobs.iter().any(|j| j.source.uid == uid && (j.worker.is_some() || j.status == Status::Waiting))
    }

    pub(super) fn forget(&mut self, uid: &str) {
        self.jobs.retain(|j| j.source.uid != uid);
        self.changed = true;
    }

    fn add(&mut self, source: Source, login: &str, status: Status) {
        self.next_id += 1;
        self.jobs.push(Job {
            id: self.next_id,
            source,
            login: login.to_owned(),
            status,
            worker: None,
            progress: Progress::default(),
            folder_ready: false,
            sample: None,
            speed: 0.,
            message: String::new(),
        });
    }

    fn start(&mut self, accounts: &Arc<Accounts>, rt: &tokio::runtime::Handle, tx: &mpsc::Sender<UiMsg>) {
        let mut free = self.slots.saturating_sub(self.jobs.iter().filter(|j| j.status == Status::Running).count());
        for job in &mut self.jobs {
            if free == 0 {
                break;
            }
            if job.status != Status::Waiting {
                continue;
            }
            free -= 1;
            job.status = Status::Running;
            job.sample = None;
            job.speed = 0.;
            if let Some(w) = &job.worker {
                w.pause.send_replace(false);
                continue;
            }
            self.next_run += 1;
            let run = self.next_run;
            let tx = tx.clone();
            let accounts = accounts.clone();
            let owner = YandexAccount { uid: job.source.uid.clone(), login: job.login.clone() };
            let source = job.source.clone();
            let (pause, rx) = watch::channel(false);
            let task = rt.spawn(async move {
                let result = match accounts.disk(&owner).await {
                    Ok(disk) => Ok(disk
                        .upload_controlled(&source.folder, vec![source.local], rx, |name, sent, size, count, phase| {
                            let progress = Progress { name: name.to_owned(), sent, size, count, phase };
                            let _ = tx.send(UiMsg::Disk(Message::Progress(run, progress)));
                        })
                        .await),
                    Err(e) => Err(e),
                };
                let _ = tx.send(UiMsg::Disk(Message::Sent(run, result)));
            });
            job.worker = Some(Worker { run, pause, abort: task.abort_handle() });
        }
    }

    fn control(&mut self, action: &str, key: i32) {
        match action {
            "slots" => self.slots = key.clamp(1, 4) as usize,
            "clear-done" => self.jobs.retain(Job::pending),
            "dismiss" => self.jobs.retain(|j| j.id != key || j.worker.is_some() || j.status == Status::Waiting),
            _ => {
                for job in &mut self.jobs {
                    if key != 0 && job.id != key {
                        continue;
                    }
                    match (action, job.status) {
                        ("pause", Status::Waiting | Status::Running) => {
                            if let Some(w) = &job.worker {
                                w.pause.send_replace(true);
                            }
                            job.status = Status::Paused;
                        }
                        ("resume", Status::Paused) => job.status = Status::Waiting,
                        ("retry", Status::Cancelled) if key == 0 => {}
                        ("retry", Status::Failed | Status::Cancelled) => {
                            job.progress = Progress::default();
                            job.folder_ready = false;
                            job.message.clear();
                            job.status = Status::Waiting;
                        }
                        ("cancel", Status::Paused | Status::Running | Status::Waiting) => {
                            if let Some(w) = job.worker.take() {
                                w.abort.abort();
                            }
                            job.status = Status::Cancelled;
                            self.refresh = Some((job.source.uid.clone(), job.source.folder.clone(), Instant::now()));
                        }
                        _ => {}
                    }
                }
            }
        }
        self.changed = true;
    }

    fn index(&self, run: u64) -> Option<usize> {
        self.jobs.iter().position(|j| j.worker.as_ref().is_some_and(|w| w.run == run))
    }

    fn persist(&self, path: &std::path::Path) -> std::io::Result<()> {
        let pending = self.jobs.iter().filter(|j| j.pending()).map(|j| j.source.clone()).collect();
        let data = serde_json::to_vec(&Saved { slots: self.slots, pending })?;
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, data)?;
        std::fs::rename(temp, path)
    }
}

impl Controller {
    pub(super) fn init_uploads(&mut self) {
        let q = &mut self.disk.uploads;
        q.slots = 2;
        if let Ok(bytes) = std::fs::read(self.paths.dir.join("uploads.json"))
            && let Ok(saved) = serde_json::from_slice::<Saved>(&bytes)
        {
            q.slots = saved.slots.clamp(1, 4);
            for source in saved.pending {
                if let Some(account) = self.settings.yandex_accounts.iter().find(|a| a.uid == source.uid)
                    && source.local.is_absolute()
                    && source.folder.starts_with(ROOT)
                {
                    q.add(source, &account.login, Status::Paused);
                }
            }
        }
        self.ui().global::<DriveUI>().set_uploads(ModelRc::from(self.disk.uploads.rows.clone()));
        self.refresh_uploads();
    }

    pub(super) fn upload(&mut self, owner: YandexAccount, folder: String, paths: Vec<PathBuf>) {
        let q = &mut self.disk.uploads;
        let mut existing: HashSet<_> = q.jobs.iter().filter(|j| j.pending()).map(|j| j.source.clone()).collect();
        let before = q.jobs.len();
        for local in paths {
            let source = Source { uid: owner.uid.clone(), folder: folder.clone(), local };
            if existing.insert(source.clone()) {
                q.add(source, &owner.login, Status::Waiting);
            }
        }
        if q.jobs.len() == before {
            self.toast("Уже в очереди. Откройте «Отправки» для управления заданием.");
            return;
        }
        q.changed = true;
        self.ui().global::<DriveUI>().set_transfer("".into());
        self.refresh_uploads();
    }

    pub(super) fn control_uploads(&mut self, action: &str, key: i32) {
        if matches!(action, "destination" | "source") {
            let ui = self.ui();
            let drive = ui.global::<DriveUI>();
            if drive.get_locked() || drive.get_adding() || !drive.get_dialog().is_empty() || ui.get_ask_visible() {
                return;
            }
            let Some(job) = self.disk.uploads.jobs.iter().find(|job| job.id == key) else { return };
            if action == "source" {
                if !crate::platform::reveal(&job.source.local) {
                    self.toast("Не удалось показать исходный файл или папку на компьютере.");
                }
                return;
            }
            let path = job.destination();
            let uid = job.source.uid.clone();
            if !self.settings.yandex_accounts.iter().any(|account| account.uid == uid) {
                self.toast("Этот аккаунт отключён. Подключите его заново.");
                return;
            }
            drive.set_tab(0);
            drive.set_transfer("".into());
            if uid != self.settings.yandex_active {
                self.settings.yandex_active = uid;
                self.save_settings();
                self.select_disk_at(path);
            } else {
                if path == self.disk.path {
                    self.filter_disk("");
                }
                self.visit_folder(path);
            }
            return;
        }
        self.disk.uploads.control(action, key);
        if matches!(action, "retry" | "dismiss" | "resume") {
            self.ui().global::<DriveUI>().set_transfer("".into());
        }
        self.refresh_uploads();
    }

    pub(super) fn refresh_uploads(&mut self) {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        let q = &mut self.disk.uploads;
        q.start(&self.accounts, &self.rt, &self.ui_tx);
        drive.set_slots(q.slots as i32);
        drive.set_paused_count(q.jobs.iter().filter(|j| j.status == Status::Paused).count() as i32);
        drive.set_errors_count(q.jobs.iter().filter(|j| j.status == Status::Failed).count() as i32);
        drive.set_running_count(q.jobs.iter().filter(|j| j.status == Status::Running).count() as i32);
        drive.set_queue_count(
            q.jobs.iter().filter(|j| matches!(j.status, Status::Waiting | Status::Running)).count() as i32
        );
        drive.set_can_clear(q.jobs.iter().any(|j| !j.pending()));
        drive.set_uploading(q.busy());
        q.rows.set_vec(q.jobs.iter().map(Job::row).collect::<Vec<_>>());
        Self::show_upload_status(q, &drive);
    }

    fn show_upload_status(q: &Queue, drive: &DriveUI<'_>) {
        if let Some(job) = q.jobs.iter().find(|j| j.status == Status::Running) {
            drive.set_upload_status(format!("{} · {} · {}", job.detail(), job.login, job.title()).into());
            drive.set_percent(job.percent());
        } else {
            drive.set_upload_status("".into());
            drive.set_percent(0.);
        }
    }

    pub(super) fn upload_progress(&mut self, run: u64, progress: Progress) {
        let ui = self.ui();
        let q = &mut self.disk.uploads;
        let Some(i) = q.index(run) else { return };
        let job = &mut q.jobs[i];
        if progress.phase == UploadPhase::FolderReady {
            job.folder_ready = true;
        }
        if job.status == Status::Running {
            job.update(progress);
            q.rows.set_row_data(i, job.row());
            Self::show_upload_status(q, &ui.global::<DriveUI>());
        }
    }

    pub(super) fn finish_upload(&mut self, run: u64, result: Result<UploadReport, String>) {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        let q = &mut self.disk.uploads;
        let Some(i) = q.index(run) else { return };
        let job = &mut q.jobs[i];
        job.worker = None;
        let result = result.and_then(|report| {
            if let Some(error) = report.first_error {
                return Err(error);
            }
            Ok(format!("Готово · {} · {}", fmt::files(report.files), fmt::folders(report.folders)))
        });
        let failed = result.is_err();
        job.status = if failed { Status::Failed } else { Status::Done };
        job.message = result.unwrap_or_else(|e| e);
        if job.source.uid == self.settings.yandex_active && job.affects(&self.disk.path) {
            q.refresh = Some((job.source.uid.clone(), self.disk.path.clone(), Instant::now()));
        }
        q.changed = true;
        let note = if failed {
            format!("{} · {}", job.login, job.message)
        } else {
            format!("На Диске · {}", job.title())
        };
        self.refresh_uploads();
        if failed {
            drive.set_failed(true);
            drive.set_transfer(note.into());
        } else if !drive.get_uploading() && !drive.get_adding() && drive.get_tab() != 1 {
            self.toast(&note);
        }
    }

    pub(in crate::controller) fn flush_uploads(&mut self) {
        let q = &mut self.disk.uploads;
        if std::mem::take(&mut q.changed) && q.persist(&self.paths.dir.join("uploads.json")).is_err() {
            self.toast("Не удалось сохранить очередь отправок.");
            return;
        }
        let Some((_, _, when)) = &q.refresh else { return };
        if when.elapsed() < Duration::from_millis(450) || self.disk.dropped.is_some() {
            return;
        }
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        if drive.get_adding() || drive.get_locked() || !drive.get_dialog().is_empty() || drive.get_searching() {
            return;
        }
        let (uid, path, _) = self.disk.uploads.refresh.take().unwrap();
        if self.settings.yandex_active == uid && self.disk.path == path {
            self.list_disk(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(uid: &str) -> Source {
        Source { uid: uid.into(), folder: "disk:/Клипы".into(), local: PathBuf::from("/videos/Title.mp4") }
    }

    #[test]
    fn destination_points_inside_created_folder_but_not_a_similarly_named_neighbour() {
        let mut q = Queue::default();
        q.add(source("1"), "alex", Status::Running);
        let job = &mut q.jobs[0];
        assert_eq!(job.destination(), "disk:/Клипы");
        job.source.folder = ROOT.into();
        job.source.local = PathBuf::from("/videos/Монтаж");
        assert_eq!(job.destination(), ROOT);
        job.folder_ready = true;
        assert_eq!(job.destination(), "disk:/Монтаж");
        assert!(job.affects(ROOT) && job.affects("disk:/Монтаж") && job.affects("disk:/Монтаж/1"));
        assert!(!job.affects("disk:/Монтаж 2"));
    }

    #[test]
    fn speed_and_remaining_time_appear_only_during_transfer() {
        let mut q = Queue::default();
        q.add(source("1"), "alex", Status::Running);
        let job = &mut q.jobs[0];
        let sample = |sent| Progress { sent, size: 64 << 20, phase: UploadPhase::Sending, ..Progress::default() };
        job.update(sample(0));
        assert!(!job.detail().contains("осталось"));
        job.sample = Some((Instant::now() - Duration::from_secs(1), 0));
        job.update(sample(10 << 20));
        assert!(job.detail().contains("МБ/с") && job.detail().contains("осталось"));
        job.status = Status::Paused;
        assert!(!job.detail().contains("МБ/с"));
    }

    #[test]
    fn paused_and_cancelled_uploads_are_distinct_and_bulk_retry_respects_cancel() {
        let mut q = Queue::default();
        q.add(source("12"), "anna", Status::Waiting);
        q.add(source("99"), "boris", Status::Failed);
        assert!(q.using("12") && !q.using("99"));
        q.control("pause", 0);
        assert!(q.jobs[0].status == Status::Paused);
        q.control("resume", 1);
        q.control("cancel", 1);
        q.control("retry", 0);
        assert!(q.jobs[0].status == Status::Cancelled);
        assert!(q.jobs[1].status == Status::Waiting);
        q.control("clear-done", 0);
        assert_eq!(q.jobs.len(), 1);
        assert_eq!(q.jobs[0].source.uid, "99");
        q.control("slots", 9);
        assert_eq!(q.slots, 4);
        q.control("slots", 0);
        assert_eq!(q.slots, 1);
    }

    #[test]
    fn save_only_unfinished_sources_without_links_or_error_text() {
        let mut q = Queue::default();
        q.add(source("1"), "alex", Status::Done);
        q.add(source("2"), "olga", Status::Cancelled);
        q.add(source("3"), "ivan", Status::Failed);
        q.add(source("4"), "petr", Status::Paused);
        q.jobs[2].message = "sensitive-response".into();
        let path = std::env::temp_dir().join(format!(
            "gydm-upload-{}-{}.json",
            std::process::id(),
            chrono::Utc::now().timestamp_micros()
        ));
        q.persist(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("sensitive-response"));
        let saved: Saved = serde_json::from_slice(&bytes).unwrap();
        assert!(saved.pending == vec![source("3"), source("4")]);
    }

    #[tokio::test]
    async fn cancellation_discards_old_attempt_and_late_messages() {
        let mut q = Queue::default();
        q.add(source("1"), "alex", Status::Running);
        let (pause, rx) = watch::channel(false);
        let task = tokio::spawn(std::future::pending::<()>());
        q.jobs[0].worker = Some(Worker { run: 7, pause, abort: task.abort_handle() });
        q.control("pause", 1);
        assert!(*rx.borrow());
        assert_eq!(q.index(7), Some(0));
        q.control("cancel", 1);
        q.control("retry", 1);
        assert_eq!(q.index(7), None);
        assert!(task.await.unwrap_err().is_cancelled());
    }
}

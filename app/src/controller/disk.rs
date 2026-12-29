//! «Мои файлы». Текущая папка относится к экрану. У отправки и заданий
//! скачивания свои снимки аккаунта и пути, не зависящие от переключателя.

mod browse;
mod details;
mod history;
mod list;
mod operations;
mod thumbnails;
mod uploads;

use super::*;
use crate::{DiskRow, DriveUI};
use gydm_core::LinkRef;
use gydm_core::settings::YandexAccount;
use gydm_providers::yandex::disk::{Item, Profile, ROOT, TRASH, UploadReport};
use tokio::task::AbortHandle;

#[derive(Default)]
pub(super) struct State {
    path: String,
    files: list::Files,
    edits: operations::Edits,
    dropped: Option<Dropped>,
    downloads: Vec<(LinkRef, PathBuf)>,
    search: Option<AbortHandle>,
    search_id: u64,
    repeat_search: bool,
    listing: Option<AbortHandle>,
    generation: u64,
    login: Option<tokio::sync::oneshot::Sender<()>>,
    uploads: uploads::Queue,
    details: details::Details,
    previous: String,
    history: history::History,
    thumbnails: thumbnails::Gallery,
    pub(super) modifying: bool,
}

impl State {
    pub(super) fn busy(&self) -> bool {
        self.uploads.busy() || self.modifying
    }
}

struct Dropped {
    generation: u64,
    paths: Vec<PathBuf>,
}

pub(super) enum Message {
    Connected(Result<Profile, String>),
    Removed(String, Result<(), String>),
    Listed(u64, Result<(Vec<Item>, Option<Profile>), String>),
    Avatar(String, Vec<u8>),
    Found(u64, usize, Vec<Item>),
    SearchDone(u64, Result<(), String>),
    Working(usize, usize),
    Modified(operations::Report),
    Destination(Option<PathBuf>),
    Sources(YandexAccount, String, Vec<PathBuf>),
    Progress(u64, uploads::Progress),
    Preview(u64, Result<details::Content, String>),
    Thumbnail(u64, String, Option<details::Content>),
    Shared(Result<Option<String>, String>),
    Sent(u64, Result<UploadReport, String>),
}

pub(crate) fn wire_disk(ui: &MainWindow, ctl: &Shared) {
    let drive = ui.global::<DriveUI>();
    {
        let mut c = ctl.borrow_mut();
        c.disk.files.sort = c.settings.yandex_sort.min(3);
        c.disk.files.reverse = c.settings.yandex_descending;
        drive.set_sort_column(c.disk.files.sort as i32);
        drive.set_descending(c.disk.files.reverse);
        drive.set_grid(c.settings.yandex_grid);
    }
    ctl.borrow_mut().init_uploads();
    let weak = Rc::downgrade(ctl);
    drive.on_manage(move |action, key| {
        if let Some(c) = weak.upgrade() {
            c.borrow_mut().control_uploads(&action, key);
        }
    });
    drive.set_redirect(crate::accounts::yandex_redirect().into());
    if let Some(path) = gydm_core::settings::desktop_dir() {
        ui.set_desktop(path.to_string_lossy().as_ref().into());
        drive.set_desktop(ui.get_desktop());
    }
    let weak = Rc::downgrade(ctl);
    drive.on_action(move |action, idx| {
        if let Some(c) = weak.upgrade() {
            c.borrow_mut().disk_action(&action, idx as usize);
        }
    });
    let weak = Rc::downgrade(ctl);
    drive.on_filter(move |query| {
        if let Some(c) = weak.upgrade() {
            c.borrow_mut().filter_disk(&query);
        }
    });
    let weak = Rc::downgrade(ctl);
    drive.on_authorize(move |id| {
        if let Some(c) = weak.upgrade() {
            c.borrow_mut().login_disk(id.trim());
        }
    });
}

fn storage_size(bytes: u64) -> String {
    let (value, unit) = if bytes >= 1 << 40 {
        (fmt::number(bytes as f64 / (1_u64 << 40) as f64, 2), "ТБ")
    } else {
        fmt::size_parts(bytes)
    };
    let short = if value.contains(',') { value.trim_end_matches('0').trim_end_matches(',') } else { &value };
    format!("{short} {unit}")
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map(|(s, _)| s).filter(|s| s.starts_with(ROOT)).unwrap_or(ROOT)
}

fn upsert(accounts: &mut Vec<YandexAccount>, account: YandexAccount) {
    if let Some(old) = accounts.iter_mut().find(|a| a.uid == account.uid) {
        *old = account;
    } else {
        accounts.push(account);
    }
}

impl Controller {
    fn disk_owner(&self) -> Option<YandexAccount> {
        self.settings.yandex_accounts.iter().find(|a| a.uid == self.settings.yandex_active).cloned()
    }

    fn disk_id(&self) -> &str {
        if self.settings.yandex_client_id.is_empty() {
            option_env!("GYDM_YANDEX_CLIENT_ID").unwrap_or("")
        } else {
            &self.settings.yandex_client_id
        }
    }

    fn disk_action(&mut self, action: &str, i: usize) {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        if action == "show" {
            self.user_picked = true;
            self.new_job = None;
            self.set_view(View::Disk);
            if self.disk.path.is_empty() {
                self.select_disk();
            }
            return;
        }
        if action == "cancel-login" {
            if let Some(cancel) = self.disk.login.take() {
                let _ = cancel.send(());
            }
            return;
        }
        if drive.get_locked() {
            return;
        }
        if !drive.get_dialog().is_empty() {
            if self.detail_action(action) {
                return;
            }
            match action {
                "browse" if drive.get_dialog() == "download" => self.browse_destination(),
                "confirm" if drive.get_dialog() == "download" => self.queue_downloads(),
                "confirm" => self.confirm_edit(),
                "cancel" => self.close_edit(),
                _ => {}
            }
            return;
        }
        if self.disk.path == TRASH
            && matches!(
                action,
                "upload" | "folder" | "download" | "one" | "deep" | "enter" | "location" | "preview" | "share"
            )
        {
            return;
        }
        match action {
            "tab" => {
                if drive.get_adding() || i > 2 {
                    return;
                }
                drive.set_tab(i as i32);
                self.hover_files(false);
                if i == 2 && self.disk.path != TRASH {
                    self.disk.previous = self.disk.path.clone();
                    self.list_disk(TRASH.into());
                } else if i != 2 && self.disk.path == TRASH {
                    self.list_disk(self.disk.previous.clone());
                }
            }
            "preview" => self.open_details(i, false),
            "share" => self.open_details(i, true),
            "scope" => {
                if let Some(scope) = ["cloud_api:disk.read", "cloud_api:disk.write", "cloud_api:disk.info"].get(i)
                    && crate::platform::set_clipboard(scope)
                {
                    self.toast(&format!("Скопировано {scope}"));
                }
            }
            "register" => {
                if !crate::platform::open_url("https://oauth.yandex.ru/client/new") {
                    drive.set_error("Откройте https://oauth.yandex.ru/client/new в браузере.".into());
                }
            }
            "copy" => {
                if crate::platform::set_clipboard(&crate::accounts::yandex_redirect()) {
                    self.toast("Адрес возврата скопирован.");
                }
            }
            "add" | "profile" => {
                self.stop_listing();
                let id = self.disk_id().to_owned();
                drive.set_client_id(id.clone().into());
                drive.set_adding(true);
                drive.set_error("".into());
                if action == "add" && !id.is_empty() {
                    self.login_disk(&id);
                }
            }
            "back" => {
                drive.set_adding(false);
                self.list_disk(self.disk.path.clone());
            }
            "switch" => {
                if let Some(account) = self.settings.yandex_accounts.get(i)
                    && self.settings.yandex_active != account.uid
                {
                    self.settings.yandex_active = account.uid.clone();
                    self.save_settings();
                    self.select_disk();
                }
            }
            "disconnect" => {
                let Some(owner) = self.disk_owner() else { return };
                if self.disk.uploads.using(&owner.uid) {
                    self.toast("Сначала завершите или отмените отправку на этот Диск.");
                    return;
                }
                self.ask = Some(Ask::DisconnectDisk(owner.uid));
                ui.set_ask_title(format!("Отключить {}?", owner.login).into());
                ui.set_ask_text("GYDM удалит токен этого аккаунта с компьютера. Файлы останутся на Диске. Для продолжения скачиваний может потребоваться повторный вход.".into());
                ui.set_ask_yes("Отключить".into());
                ui.set_ask_no("Отмена".into());
                ui.set_ask_danger(true);
                ui.set_ask_visible(true);
            }
            "enter" => {
                if let Some(item) = self.disk.files.get(i).filter(|item| item.is_dir()) {
                    self.visit_folder(item.path.clone());
                }
            }
            "history" => {
                self.navigate_disk(i == 1);
            }
            "root" => self.visit_folder(ROOT.into()),
            "up" => self.visit_folder(parent(&self.disk.path).into()),
            "refresh" => self.list_disk(self.disk.path.clone()),
            "location" => {
                if let Some(item) = self.disk.files.get(i) {
                    self.visit_folder(parent(&item.path).into());
                }
            }
            "toggle" | "all" | "none" => {
                match action {
                    "toggle" => self.disk.files.toggle(i),
                    "all" => self.disk.files.toggle_all(),
                    _ => self.disk.files.uncheck(),
                }
                drive.set_selected(self.disk.files.selected());
            }
            "grid" => {
                self.settings.yandex_grid = i == 1;
                drive.set_grid(self.settings.yandex_grid);
                self.save_settings();
            }
            "sort" if i <= 3 && !drive.get_searching() => {
                self.disk.files.sort_by(i);
                drive.set_sort_column(i as i32);
                drive.set_descending(self.disk.files.reverse);
                self.settings.yandex_sort = i;
                self.settings.yandex_descending = self.disk.files.reverse;
                self.save_settings();
            }
            "deep" => self.start_search(),
            "clear" => self.filter_disk(""),
            "stop-search" => {
                self.stop_search();
                self.disk.repeat_search = false;
                self.disk.files.finish_search();
                drive.set_search_status("Поиск остановлен".into());
            }
            "restore" | "purge" | "mkdir" | "rename" | "trash" | "cut" | "copy-files" | "paste-files"
            | "cancel-clipboard" => self.edit_disk(action, (i != usize::MAX).then_some(i)),
            "one" => self.pick_destination(Some(i)),
            "download" => self.pick_destination(None),
            "upload" | "folder" => self.pick_sources(action == "folder"),
            "stop" => drive.set_transfer("".into()),
            _ => {}
        }
    }

    fn login_disk(&mut self, id: &str) {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        if drive.get_locked() || !drive.get_adding() {
            return;
        }
        if id.len() != 32 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
            drive.set_error("Проверьте ClientID. В нём должно быть 32 символа из цифр и букв a–f.".into());
            return;
        }
        drive.set_locked(true);
        drive.set_error("".into());
        let accounts = self.accounts.clone();
        let tx = self.ui_tx.clone();
        let (cancel, rx) = tokio::sync::oneshot::channel();
        self.disk.login = Some(cancel);
        let id = id.to_owned();
        drive.set_client_id(id.clone().into());
        self.rt.spawn(async move {
            let r = accounts.connect_disk(id, rx).await;
            let _ = tx.send(UiMsg::Disk(Message::Connected(r)));
        });
    }

    pub(super) fn disconnect_disk(&mut self, uid: String) {
        self.ui().global::<DriveUI>().set_locked(true);
        let accounts = self.accounts.clone();
        let tx = self.ui_tx.clone();
        self.rt.spawn(async move {
            let r = accounts.disconnect_disk(uid.clone()).await;
            let _ = tx.send(UiMsg::Disk(Message::Removed(uid, r)));
        });
    }

    fn select_disk(&mut self) {
        self.select_disk_at(ROOT.to_owned());
    }

    fn select_disk_at(&mut self, path: String) {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        let accounts = &self.settings.yandex_accounts;
        let index = accounts.iter().position(|a| a.uid == self.settings.yandex_active).unwrap_or(0);
        let names: Vec<SharedString> = accounts.iter().map(|a| a.login.as_str().into()).collect();
        drive.set_accounts(ModelRc::new(VecModel::from(names)));
        drive.set_current(index as i32);
        drive.set_space("".into());
        drive.set_free("".into());
        drive.set_usage(0.);
        drive.set_avatar(slint::Image::default());
        drive.set_initial(
            accounts
                .get(index)
                .and_then(|a| a.login.chars().next())
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_default()
                .into(),
        );
        self.disk.edits = operations::Edits::default();
        drive.set_clipboard("".into());
        drive.set_dialog("".into());
        drive.set_error("".into());
        drive.set_client_id(self.disk_id().into());
        drive.set_adding(accounts.is_empty());
        self.settings.yandex_active = accounts.get(index).map(|a| a.uid.clone()).unwrap_or_default();
        self.disk.previous = ROOT.into();
        self.disk.history = history::History::default();
        drive.set_transfer("".into());
        if accounts.is_empty() {
            drive.set_tab(0);
        }
        self.disk.path.clear(); // Даже в корне совпадающие имена разных аккаунтов независимы.
        self.list_disk(if drive.get_tab() == 2 { TRASH.into() } else { path });
        if let Some(owner) = self.disk_owner() {
            let accounts = self.accounts.clone();
            let tx = self.ui_tx.clone();
            self.rt.spawn(async move {
                if let Ok(disk) = accounts.disk(&owner).await
                    && let Some(avatar) = disk.avatar(&owner.uid).await
                {
                    let _ = tx.send(UiMsg::Disk(Message::Avatar(owner.uid, avatar)));
                }
            });
        }
    }

    fn stop_listing(&mut self) {
        self.disk.thumbnails.reset();
        self.stop_search();
        self.hover_files(false);
        self.disk.generation += 1;
        if let Some(task) = self.disk.listing.take() {
            task.abort();
        }
        self.ui().global::<DriveUI>().set_loading(false);
    }

    fn list_disk(&mut self, path: String) {
        self.stop_listing();
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        self.disk.history.sync(&drive);
        let same = path == self.disk.path;
        self.disk.repeat_search &= same;
        self.disk.files.clear(same);
        if !same {
            drive.set_query("".into());
        }
        drive.set_search_status("".into());
        drive.set_rows(ModelRc::from(self.disk.files.rows.clone()));
        drive.set_selected(0);
        self.disk.path = path.clone();
        drive.set_path(path.trim_start_matches("disk:").into());
        drive.set_error("".into());
        let Some(owner) = self.disk_owner() else { return };
        drive.set_loading(true);
        let generation = self.disk.generation;
        let accounts = self.accounts.clone();
        let tx = self.ui_tx.clone();
        let task = self.rt.spawn(async move {
            let result = async {
                let disk = accounts.disk(&owner).await?;
                let contents =
                    async { if path == TRASH { disk.trash_contents().await } else { disk.browse(&path).await } };
                let (items, profile) = tokio::join!(contents, disk.profile());
                if profile.as_ref().is_ok_and(|p| p.account.uid != owner.uid) {
                    return Err("Аккаунт не совпадает с выбранным. Войдите через Яндекс заново.".into());
                }
                Ok((items.map_err(|e| e.to_string())?, profile.ok()))
            }
            .await;
            let _ = tx.send(UiMsg::Disk(Message::Listed(generation, result)));
        });
        self.disk.listing = Some(task.abort_handle());
    }

    fn pick_destination(&mut self, one: Option<usize>) {
        let Some(owner) = self.disk_owner() else { return };
        let links = self.disk.files.downloads(&owner, &self.disk.path, one);
        if links.is_empty() {
            return;
        }
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        drive.set_dialog_text(
            format!("{} · Выбрано для скачивания — {}. Существующие файлы будут пропущены.", owner.login, links.len())
                .into(),
        );
        self.disk.downloads = links;
        drive.set_dialog_error("".into());
        drive.set_name(self.settings.download_dir.display().to_string().into());
        drive.set_dialog("download".into());
    }

    fn browse_destination(&self) {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        drive.set_locked(true);
        let start = PathBuf::from(drive.get_name().as_str());
        let tx = self.ui_tx.clone();
        self.rt.spawn(async move {
            let mut dialog = rfd::AsyncFileDialog::new().set_title("Скачать с Яндекс Диска в папку");
            if start.is_dir() {
                dialog = dialog.set_directory(start);
            }
            let dest = dialog.pick_folder().await.map(|h| h.path().to_owned());
            let _ = tx.send(UiMsg::Disk(Message::Destination(dest)));
        });
    }

    fn queue_downloads(&mut self) {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        let dest = PathBuf::from(drive.get_name().trim().trim_matches('"'));
        if !dest.is_absolute() || dest.is_file() {
            drive.set_dialog_error("Укажите полный путь к папке или выберите её через «Обзор…».".into());
            return;
        }
        let links = std::mem::take(&mut self.disk.downloads);
        self.close_edit();
        if self.settings.download_dir != dest {
            self.settings.download_dir = dest.clone();
            self.save_settings();
        }
        let total = links.len();
        for (link, relative) in links {
            let start = StartOpts {
                dest: dest.join(relative),
                make_sub: true,
                conflict: ConflictMode::Skip,
                now: false,
                ignore_space: false,
            };
            self.send(Command::AddResource { link, start });
        }
        self.toast(&format!("В очередь добавлено заданий — {total}. Уже существующие файлы будут пропущены."));
    }

    fn pick_sources(&self, folder: bool) {
        let Some(owner) = self.disk_owner() else { return };
        self.ui().global::<DriveUI>().set_locked(true);
        let path = self.disk.path.clone();
        let tx = self.ui_tx.clone();
        self.rt.spawn(async move {
            let dialog = rfd::AsyncFileDialog::new().set_title(format!("Отправить в {} · {path}", owner.login));
            let files = if folder {
                dialog.pick_folder().await.into_iter().collect()
            } else {
                dialog.pick_files().await.unwrap_or_default()
            };
            let paths = files.into_iter().map(|h| h.path().to_owned()).collect();
            let _ = tx.send(UiMsg::Disk(Message::Sources(owner, path, paths)));
        });
    }

    pub(super) fn disk_message(&mut self, message: Message) {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        match message {
            Message::Connected(r) => {
                self.disk.login = None;
                drive.set_locked(false);
                match r {
                    Ok(profile) => {
                        self.settings.yandex_client_id = drive.get_client_id().to_string();
                        self.settings.yandex_active = profile.account.uid.clone();
                        upsert(&mut self.settings.yandex_accounts, profile.account);
                        self.save_settings();
                        self.select_disk();
                        if self.view == View::Disk {
                            self.show_window();
                        }
                    }
                    Err(e) => drive.set_error(e.into()),
                }
            }
            Message::Removed(uid, result) => {
                drive.set_locked(false);
                if let Err(e) = result {
                    self.info("Не удалось отключить Диск", &e);
                    return;
                }
                self.settings.yandex_accounts.retain(|a| a.uid != uid);
                self.disk.uploads.forget(&uid);
                self.refresh_uploads();
                self.select_disk();
                self.save_settings();
            }
            Message::Listed(generation, result) => {
                if generation != self.disk.generation {
                    return;
                }
                self.disk.listing = None;
                drive.set_loading(false);
                match result {
                    Ok((items, profile)) => {
                        if let Some(p) = profile.filter(|p| p.total > 0) {
                            drive.set_space(format!("{} из {}", storage_size(p.used), storage_size(p.total)).into());
                            drive.set_free(storage_size(p.total.saturating_sub(p.used)).into());
                            drive.set_usage((100. * p.used as f64 / p.total as f64).min(100.) as f32);
                        }
                        self.disk.files.replace(items);
                        drive.set_selected(self.disk.files.selected());
                        if self.disk.repeat_search {
                            self.start_search();
                        }
                    }
                    Err(e) => drive.set_error(e.into()),
                }
            }
            Message::Avatar(uid, bytes) => {
                if uid == self.settings.yandex_active
                    && let Ok(image) = slint::Image::load_from_data(&bytes, None)
                {
                    drive.set_avatar(image);
                }
            }
            Message::Found(id, n, items) => {
                if id == self.disk.search_id {
                    self.disk.files.extend(items);
                    drive.set_selected(self.disk.files.selected());
                    drive.set_search_status(format!("Проверено {}", fmt::folders(n)).into());
                }
            }
            Message::SearchDone(id, result) => {
                if id == self.disk.search_id {
                    self.disk.search = None;
                    drive.set_searching(false);
                    self.disk.files.finish_search();
                    drive.set_search_status(
                        result.map_or_else(|e| format!("Поиск прерван. {e}"), |_| "С учётом подпапок".into()).into(),
                    );
                }
            }
            Message::Working(n, total) => drive.set_working(format!("Обработка · {n} из {total}").into()),
            Message::Modified(report) => self.finish_edit(report),
            Message::Destination(dest) => {
                drive.set_locked(false);
                if let Some(dest) = dest {
                    drive.set_name(dest.display().to_string().into());
                    drive.set_dialog_error("".into());
                }
            }
            Message::Sources(owner, path, paths) => {
                drive.set_locked(false);
                if !paths.is_empty() {
                    self.upload(owner, path, paths);
                }
            }
            Message::Progress(id, progress) => self.upload_progress(id, progress),
            Message::Sent(id, result) => self.finish_upload(id, result),
            Message::Preview(id, result) => self.show_preview(id, result),
            Message::Thumbnail(id, url, picture) if id == self.disk.generation => {
                self.disk.thumbnails.finish(url, picture);
            }
            Message::Thumbnail(..) => {}
            Message::Shared(result) => self.finish_share(result),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_has_no_redundant_zeroes() {
        assert_eq!(storage_size(1 << 40), "1 ТБ");
        assert_eq!(storage_size(100 << 30), "100 ГБ");
        assert_eq!(storage_size(3 << 29), "1,5 ГБ");
        assert_eq!(storage_size(0), "0 КБ");
    }

    #[test]
    fn returns_to_disk_root() {
        assert_eq!(parent("disk:/Каталог/Ещё один"), "disk:/Каталог");
        assert_eq!(parent("disk:/Каталог"), ROOT);
        assert_eq!(parent(ROOT), ROOT);
    }

    #[test]
    fn reconnect_replaces_only_the_same_uid() {
        let mut accounts = Vec::new();
        for (uid, login) in [("1", "alice"), ("2", "bob"), ("1", "alice-renamed")] {
            upsert(&mut accounts, YandexAccount { uid: uid.into(), login: login.into() });
        }
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].login, "alice-renamed");
        assert_eq!(accounts[1].login, "bob");
    }
}

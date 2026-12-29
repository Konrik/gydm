//! Проверка, скачивание и установка обновлений.
use super::*;
impl Controller {
    // ---------------- обновления ----------------

    pub(super) fn set_update_status(&mut self, text: String) {
        self.update_status = text;
        if let Some(w) = &self.settings_window {
            w.set_update_status(self.update_status.clone().into());
            w.set_update_busy(self.upd == Upd::Checking);
        }
    }

    /// Проверить, нет ли новой версии. `manual` — нажали «Проверить сейчас».
    pub fn check_update(&mut self, manual: bool) {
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

    pub(super) fn update_checked(&mut self, manual: bool, result: Result<Release, String>) {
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

    pub(super) fn show_update_window(&mut self) {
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
        if cfg!(target_os = "macos") {
            w.set_status(
                "После загрузки ZIP откроется Finder. Распакуйте архив и замените GYDM.app в папке «Программы».".into(),
            );
        }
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

    pub(super) fn close_update_window(&mut self) {
        if let Some(w) = self.update_window.take() {
            let _ = w.hide();
        }
    }

    pub(super) fn update_later(&mut self) {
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
        let url = if cfg!(target_os = "macos") {
            r.macos_url.clone()
        } else {
            match kind {
                InstallKind::Installed => r.setup_url.clone(),
                InstallKind::Portable => r.portable_url.clone(),
            }
        };
        let Some(url) = url else {
            self.upd = Upd::Failed;
            if let Some(w) = &self.update_window {
                w.set_stage(3);
                w.set_status("В выпуске нет нужного файла. Скачайте обновление со страницы выпуска.".into());
            }
            return;
        };
        let digest = r.digests.get(&url).cloned().unwrap_or_default();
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
            let r = update::download(&http, &url, &dest, &digest, move |got, total| {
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

    pub(super) fn update_downloaded(&mut self, r: Result<PathBuf, String>) {
        match r {
            Ok(p) => {
                tracing::info!("обновление скачано: {}", p.display());
                if cfg!(target_os = "macos") {
                    self.upd = Upd::Idle;
                    self.close_update_window();
                    self.set_update_status("Архив проверен. Замените GYDM.app в папке «Программы».".into());
                    crate::platform::reveal(&p);
                    self.toast("Распакуйте архив и замените GYDM.app в папке «Программы».");
                    return;
                }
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
    pub(super) fn maybe_auto_install(&mut self) {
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

    pub(super) fn busy(&self) -> bool {
        self.disk.busy() || self.jobs.values().any(|j| matches!(j.state, JobState::Running | JobState::Reading))
    }

    /// Закрыть программу и поставить обновление (сам запуск — после остановки движка).
    pub(super) fn install(&mut self, path: PathBuf, relaunch: bool) {
        if self.disk.busy() {
            self.install_on_exit = true;
            if let Some(w) = &self.update_window {
                w.set_status("Дождитесь завершения операции на Яндекс Диске, затем установите обновление.".into());
            }
            return;
        }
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
}

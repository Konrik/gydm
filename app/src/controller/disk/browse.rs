//! Поиск и перетаскивание привязаны к открытой папке и аккаунту.
use super::*;

impl Controller {
    pub(super) fn stop_search(&mut self) {
        self.disk.search_id += 1;
        if let Some(task) = self.disk.search.take() {
            task.abort();
        }
        self.ui().global::<DriveUI>().set_searching(false);
    }

    pub(super) fn filter_disk(&mut self, text: &str) {
        self.stop_search();
        self.disk.repeat_search = false;
        self.disk.files.filter(text);
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        drive.set_query(text.into());
        drive.set_search_status("".into());
        drive.set_selected(self.disk.files.selected());
    }

    pub(super) fn start_search(&mut self) {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        let Some(owner) = self.disk_owner() else { return };
        let query = drive.get_query();
        if query.trim().is_empty() || drive.get_loading() || !drive.get_error().is_empty() {
            return;
        }
        self.filter_disk(&query);
        self.disk.repeat_search = true;
        let id = self.disk.search_id;
        let roots = self.disk.files.directories();
        let accounts = self.accounts.clone();
        let tx = self.ui_tx.clone();
        drive.set_searching(true);
        drive.set_search_status("Ищу в подпапках…".into());
        let query = query.to_string();
        let task = self.rt.spawn(async move {
            let result = match accounts.disk(&owner).await {
                Ok(disk) => disk
                    .search_in_folders(roots, &query, |n, items| {
                        let _ = tx.send(UiMsg::Disk(Message::Found(id, n, items)));
                    })
                    .await
                    .map_err(|e| e.to_string()),
                Err(err) => Err(err),
            };
            let _ = tx.send(UiMsg::Disk(Message::SearchDone(id, result)));
        });
        self.disk.search = Some(task.abort_handle());
    }

    fn can_drop(&self) -> bool {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        self.view == View::Disk
            && !ui.get_ask_visible()
            && !drive.get_adding()
            && !drive.get_locked()
            && !drive.get_loading()
            && drive.get_error().is_empty()
            && drive.get_dialog().is_empty()
            && self.disk.path != TRASH
            && self.disk_owner().is_some()
    }

    pub(in crate::controller) fn hover_files(&self, show: bool) {
        self.ui().global::<DriveUI>().set_dragging(show && self.can_drop());
    }

    pub(in crate::controller) fn drop_file(&mut self, path: PathBuf) {
        self.hover_files(false);
        if !self.can_drop() {
            if self.view == View::Disk {
                self.toast("Дождитесь окончания текущей операции и откройте папку на Диске.");
            } else {
                self.toast("Для отправки откройте папку в «Моих файлах» и перетащите файлы туда.");
            }
            return;
        }
        // winit присылает по одному событию на путь, в том числе для группы файлов.
        let generation = self.disk.generation;
        let dropped = self.disk.dropped.get_or_insert_with(|| Dropped { generation, paths: Vec::new() });
        dropped.paths.push(path);
    }

    pub(in crate::controller) fn flush_dropped_files(&mut self) {
        let Some(batch) = self.disk.dropped.take() else { return };
        if self.can_drop()
            && batch.generation == self.disk.generation
            && let Some(owner) = self.disk_owner()
        {
            self.upload(owner, self.disk.path.clone(), batch.paths);
        } else {
            self.toast("Отправка отменена. Перетащите файлы в нужную папку ещё раз.");
        }
    }
}

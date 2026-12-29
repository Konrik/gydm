//! Сначала запоминаем точные пути. При переносе ждём, пока пользователь откроет
//! папку назначения. Смена аккаунта сбрасывает всё подготовленное.
use super::*;

#[derive(Default)]
pub(super) struct Edits {
    pending: Option<Edit>,
    clipboard: Option<Edit>,
}

#[derive(Clone)]
enum Edit {
    New,
    Rename(String),
    Trash(Vec<String>),
    Restore(Vec<String>),
    Purge(Vec<String>),
    Transfer { paths: Vec<String>, copy: bool },
}

impl Edit {
    fn paths(&self) -> &[String] {
        match self {
            Self::New => &[],
            Self::Rename(path) => std::slice::from_ref(path),
            Self::Restore(paths) | Self::Purge(paths) | Self::Trash(paths) | Self::Transfer { paths, .. } => paths,
        }
    }

    fn title(&self) -> &'static str {
        match self {
            Self::New => "Папка создана",
            Self::Rename(_) => "Имя изменено",
            Self::Trash(_) => "Перемещено в корзину",
            Self::Restore(_) => "Восстановлено на Диске",
            Self::Purge(_) => "Удалено из корзины",
            Self::Transfer { copy: true, .. } => "Скопировано",
            Self::Transfer { copy: false, .. } => "Перемещено",
        }
    }
}

pub(in crate::controller) struct Report {
    edit: Edit,
    completed: usize,
    failed: Vec<String>,
    error: Option<String>,
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn validate_name(name: &str) -> Result<(), &'static str> {
    if matches!(name.trim(), "" | "." | "..") {
        Err("Введите имя файла или папки.")
    } else if name.contains(['/', '\\']) || name.chars().any(char::is_control) {
        Err("В имени нельзя использовать / и \\ или перенос строки.")
    } else if name.chars().count() > 255 {
        Err("Введите не больше 255 символов.")
    } else {
        Ok(())
    }
}

impl Controller {
    pub(super) fn edit_disk(&mut self, action: &str, one: Option<usize>) {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        if action == "cancel-clipboard" {
            self.set_disk_clipboard(None);
            return;
        }
        if (self.disk.path == TRASH) != matches!(action, "restore" | "purge") {
            return;
        }
        if drive.get_loading() || !drive.get_error().is_empty() {
            self.toast("Дождитесь окончания загрузки и откройте нужную папку.");
            return;
        }
        let Some(owner) = self.disk_owner() else { return };
        if action == "paste-files" {
            if let Some(edit) = self.disk.edits.clipboard.clone() {
                self.run_edit(edit, String::new());
            }
            return;
        }
        let paths: Vec<_> = self.disk.files.targets(one).iter().map(|it| it.path.clone()).collect();
        if action != "mkdir" && paths.is_empty() {
            return;
        }
        let mut name = String::new();
        let mut context = format!("{} · {}", owner.login, drive.get_path());
        let edit = match action {
            "mkdir" => Edit::New,
            "rename" if paths.len() == 1 => {
                name = basename(&paths[0]).to_owned();
                context = format!("{} · {}", owner.login, parent(&paths[0]).trim_start_matches("disk:"));
                Edit::Rename(paths[0].clone())
            }
            "restore" | "purge" => {
                let selected = self.disk.files.targets(one);
                let label = if selected.len() == 1 {
                    format!("«{}»", selected[0].name)
                } else {
                    format!("{} {}", selected.len(), fmt::plural(selected.len(), "объект", "объекта", "объектов"))
                };
                if action == "purge" {
                    context = format!(
                        "Навсегда удалить {label} из корзины аккаунта {}? Восстановить эти данные будет невозможно.",
                        owner.login
                    );
                    Edit::Purge(paths)
                } else {
                    context = format!(
                        "Вернуть {label} в исходную папку аккаунта {}? Существующие файлы останутся без изменений.",
                        owner.login
                    );
                    Edit::Restore(paths)
                }
            }
            "trash" => {
                let objects = if paths.len() == 1 {
                    format!("«{}»", paths[0].trim_start_matches("disk:"))
                } else {
                    format!("{} {}", paths.len(), fmt::plural(paths.len(), "объект", "объекта", "объектов"))
                };
                context = format!(
                    "Переместить {objects} в корзину аккаунта {}? Папки переместятся со всем содержимым. Восстановить их можно в корзине Яндекс Диска.",
                    owner.login
                );
                Edit::Trash(paths)
            }
            "cut" | "copy-files" => {
                self.set_disk_clipboard(Some(Edit::Transfer { paths, copy: action == "copy-files" }));
                self.disk.files.uncheck();
                drive.set_selected(0);
                return;
            }
            _ => return,
        };
        self.disk.edits.pending = Some(edit);
        drive.set_name(name.into());
        drive.set_dialog_text(context.into());
        drive.set_dialog_error("".into());
        drive.set_dialog(action.into());
    }

    fn set_disk_clipboard(&mut self, transfer: Option<Edit>) {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        let Some(Edit::Transfer { paths, copy }) = transfer else {
            self.disk.edits.clipboard = None;
            drive.set_clipboard("".into());
            return;
        };
        let text = if paths.len() == 1 {
            format!("«{}»", basename(&paths[0]))
        } else {
            format!("{} {}", paths.len(), fmt::plural(paths.len(), "объект", "объекта", "объектов"))
        };
        drive.set_copying(copy);
        drive.set_clipboard(text.into());
        self.disk.edits.clipboard = Some(Edit::Transfer { paths, copy });
    }

    pub(super) fn close_edit(&mut self) {
        self.disk.edits.pending = None;
        self.disk.downloads.clear();
        self.ui().global::<DriveUI>().set_dialog("".into());
    }

    pub(super) fn confirm_edit(&mut self) {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        let Some(edit) = self.disk.edits.pending.clone() else { return };
        let name = drive.get_name().trim().to_owned();
        if matches!(edit, Edit::New | Edit::Rename(_))
            && let Err(e) = validate_name(&name)
        {
            drive.set_dialog_error(e.into());
            return;
        }
        if let Edit::Rename(old) = &edit
            && basename(old) == name
        {
            self.close_edit();
            return;
        }
        self.run_edit(edit, name);
    }

    fn run_edit(&mut self, edit: Edit, name: String) {
        let Some(owner) = self.disk_owner() else { return };
        let folder = self.disk.path.clone();
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        self.stop_search();
        self.disk.modifying = true;
        drive.set_locked(true);
        drive.set_dialog_error("".into());
        drive.set_working("Выполняю…".into());
        let tx = self.ui_tx.clone();
        let accounts = self.accounts.clone();
        self.rt.spawn(async move {
            let mut completed = 0;
            let mut failed = Vec::new();
            let mut error = None;
            match accounts.disk(&owner).await {
                Err(e) => {
                    failed.extend_from_slice(edit.paths());
                    error = Some(e);
                }
                Ok(disk) => {
                    let total = edit.paths().len().max(1);
                    for i in 0..total {
                        if total > 1 {
                            let _ = tx.send(UiMsg::Disk(Message::Working(i + 1, total)));
                        }
                        let path = edit.paths().get(i).map(String::as_str).unwrap_or("");
                        let result = match &edit {
                            Edit::New => disk.create_folder(&folder, &name).await,
                            Edit::Rename(old) => disk.transfer(old, parent(old), &name, false).await,
                            Edit::Trash(_) => disk.trash(path).await,
                            Edit::Restore(_) => disk.restore(path).await,
                            Edit::Purge(_) => disk.delete_forever(path).await,
                            Edit::Transfer { copy, .. } => disk.transfer(path, &folder, basename(path), *copy).await,
                        };
                        match result {
                            Ok(()) => completed += 1,
                            Err(e) => {
                                failed.push(path.to_owned());
                                error.get_or_insert_with(|| {
                                    if total == 1 { e.to_string() } else { format!("«{}» · {e}", basename(path)) }
                                });
                            }
                        }
                    }
                }
            }
            let _ = tx.send(UiMsg::Disk(Message::Modified(Report { edit, completed, failed, error })));
        });
    }

    pub(super) fn finish_edit(&mut self, report: Report) {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        self.disk.modifying = false;
        drive.set_locked(false);
        drive.set_working("".into());
        if matches!(report.edit, Edit::New | Edit::Rename(_))
            && let Some(e) = &report.error
        {
            drive.set_dialog_error(e.as_str().into());
            return;
        }
        self.close_edit();
        if let Edit::Transfer { copy, .. } = report.edit {
            self.set_disk_clipboard(
                (!report.failed.is_empty()).then(|| Edit::Transfer { paths: report.failed.clone(), copy }),
            );
        } else if report.completed > 0 && !matches!(report.edit, Edit::New) {
            self.set_disk_clipboard(None);
        }
        if let Some(e) = report.error {
            drive.set_failed(true);
            drive.set_transfer(
                format!("Готово {} из {}. {e}", report.completed, report.completed + report.failed.len()).into(),
            );
        } else {
            drive.set_transfer("".into());
            self.toast(report.edit.title());
        }
        if matches!(report.edit, Edit::New) {
            self.filter_disk("");
        }
        self.list_disk(self.disk.path.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_new_name_is_one_component() {
        for s in ["", "  ", " . ", "..", "A/B", "A\\B", "A\nB", &"x".repeat(256)] {
            assert!(validate_name(s).is_err());
        }
        assert!(validate_name("Съёмка № 3 & музыка #1.mov").is_ok());
    }
}

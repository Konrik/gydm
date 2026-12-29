//! Предпросмотр и публикация используют независимые операции.
//! Просмотр никогда не открывает доступ к файлу по публичной ссылке.
use super::*;
use gydm_providers::yandex::disk::Preview;

#[derive(Default)]
pub(super) struct Details {
    row: usize,
    task: Option<AbortHandle>,
    generation: u64,
    refresh: bool,
}

pub(in crate::controller) enum Content {
    Picture(u32, u32, Vec<u8>),
    Text(String),
}

pub(super) fn decode(bytes: Vec<u8>, width: u32, height: u32) -> Result<Content, String> {
    let error = || "Не удалось показать изображение. Скачайте файл для просмотра.".to_owned();
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().map_err(|_| error())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().map_err(|_| error())?;
    let scaled = if image.width() > width || image.height() > height { image.thumbnail(width, height) } else { image };
    let pixels = scaled.into_rgba8();
    Ok(Content::Picture(pixels.width(), pixels.height(), pixels.into_raw()))
}

impl Controller {
    pub(super) fn open_details(&mut self, row: usize, share: bool) {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        let Some(owner) = self.disk_owner() else { return };
        // Пока открыт диалог, завершение поиска не должно пересортировать строки.
        if drive.get_searching() {
            self.stop_search();
        }
        let Some(item) = self.disk.files.get(row) else { return };
        if item.is_dir() && !share || !item.path.starts_with(ROOT) {
            return;
        }
        let path = item.path.clone();
        let size = item.size;
        let link = item.shared_link().unwrap_or("");
        self.disk.details.row = row;
        self.disk.details.generation += 1;
        drive.set_name(item.name.as_str().into());
        drive.set_dialog_text(format!("{}  ·  {}", owner.login, path.trim_start_matches("disk:")).into());
        drive.set_dialog_error("".into());
        drive.set_public_link(link.into());
        if share {
            drive.set_dialog(if link.is_empty() { "publish" } else { "shared" }.into());
            return;
        }
        drive.set_dialog("preview".into());
        drive.set_preview_loading(true);
        drive.set_preview_text("".into());
        drive.set_picture(slint::Image::default());
        let tx = self.ui_tx.clone();
        let accounts = self.accounts.clone();
        let id = self.disk.details.generation;
        self.disk.details.task = Some(
            self.rt
                .spawn(async move {
                    let result = async {
                        let disk = accounts.disk(&owner).await?;
                        match disk.preview(&path, size).await.map_err(|e| e.to_string())? {
                            Preview::Text(s) => Ok(Content::Text(s)),
                            Preview::Picture(bytes) => tokio::task::spawn_blocking(move || decode(bytes, 1600, 1200))
                                .await
                                .map_err(|_| "Не удалось прочитать изображение.".to_string())?,
                        }
                    }
                    .await;
                    let _ = tx.send(UiMsg::Disk(Message::Preview(id, result)));
                })
                .abort_handle(),
        );
    }

    pub(super) fn show_preview(&mut self, id: u64, result: Result<Content, String>) {
        if id != self.disk.details.generation {
            return;
        }
        self.disk.details.task = None;
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        drive.set_preview_loading(false);
        match result {
            Ok(Content::Text(text)) => drive.set_preview_text(text.into()),
            Ok(Content::Picture(w, h, data)) => {
                let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&data, w, h);
                drive.set_picture(slint::Image::from_rgba8(buffer));
            }
            Err(e) => drive.set_dialog_error(e.into()),
        }
    }

    pub(super) fn detail_action(&mut self, action: &str) -> bool {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        let mode = drive.get_dialog();
        if !matches!(mode.as_str(), "preview" | "publish" | "shared" | "unpublish") {
            return false;
        }
        let row = self.disk.details.row;
        match action {
            "cancel" | "preview-download" | "preview-share" => {
                if let Some(task) = self.disk.details.task.take() {
                    task.abort();
                }
                self.disk.details.generation += 1;
                drive.set_picture(slint::Image::default());
                drive.set_preview_text("".into());
                drive.set_public_link("".into());
                drive.set_dialog("".into());
                if std::mem::take(&mut self.disk.details.refresh) {
                    self.list_disk(self.disk.path.clone());
                } else if action == "preview-download" {
                    self.pick_destination(Some(row));
                } else if action == "preview-share" {
                    self.open_details(row, true);
                }
            }
            "copy-public" if mode == "shared" => self.copy_shared_link(),
            "revoke" if mode == "shared" => {
                drive.set_dialog_error("".into());
                drive.set_dialog("unpublish".into());
            }
            "confirm" if mode == "publish" || mode == "unpublish" => {
                let Some(owner) = self.disk_owner() else { return true };
                let Some(item) = self.disk.files.get(row) else { return true };
                let path = item.path.clone();
                self.disk.modifying = true;
                self.disk.details.refresh = true;
                drive.set_locked(true);
                drive.set_dialog_error("".into());
                let tx = self.ui_tx.clone();
                let accounts = self.accounts.clone();
                let publish = mode == "publish";
                self.rt.spawn(async move {
                    let result = async {
                        let disk = accounts.disk(&owner).await?;
                        if publish {
                            disk.publish(&path).await.map(Some)
                        } else {
                            disk.unpublish(&path).await.map(|_| None)
                        }
                        .map_err(|e| e.to_string())
                    }
                    .await;
                    let _ = tx.send(UiMsg::Disk(Message::Shared(result)));
                });
            }
            _ => {}
        }
        true
    }

    fn copy_shared_link(&mut self) {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        if crate::platform::set_clipboard(&drive.get_public_link()) {
            drive.set_dialog_error("".into());
            self.toast("Публичная ссылка скопирована");
        } else {
            drive.set_dialog_error("Не удалось скопировать. Выделите ссылку и скопируйте её вручную.".into());
        }
    }

    pub(super) fn finish_share(&mut self, result: Result<Option<String>, String>) {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        self.disk.modifying = false;
        drive.set_locked(false);
        match result {
            Ok(Some(link)) => {
                drive.set_public_link(link.into());
                drive.set_dialog("shared".into());
                self.copy_shared_link();
            }
            Ok(None) => {
                self.detail_action("cancel");
                self.toast("Публичный доступ закрыт");
            }
            Err(e) => drive.set_dialog_error(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_image_but_not_html() {
        let image = decode(include_bytes!("../../../ui/icon.png").to_vec(), 96, 64);
        assert!(
            matches!(image,Ok(Content::Picture(w,h,data)) if w>0 && h>0 && w<=96 && h<=64 && data.len()==(w*h*4)as usize)
        );
        assert!(decode(b"<html>no image</html>".to_vec(), 96, 64).is_err());
    }
}

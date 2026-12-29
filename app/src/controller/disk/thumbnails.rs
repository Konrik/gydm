//! Загружаем только видимые плитки и небольшой запас для прокрутки.
//! В Slint передаём декодированные пиксели. Ссылки Яндекса остаются в памяти.
use super::*;
use std::ops::Range;

#[derive(Default)]
pub(super) struct Gallery {
    tasks: HashMap<String, AbortHandle>,
    cache: HashMap<String, slint::Image>,
    painted: Range<usize>,
    revision: Option<u64>,
}

impl Gallery {
    pub(super) fn reset(&mut self) {
        for (_, task) in self.tasks.drain() {
            task.abort();
        }
        self.cache.clear();
        self.painted = 0..0;
        self.revision = None;
    }

    pub(super) fn finish(&mut self, url: String, picture: Option<details::Content>) {
        if self.tasks.remove(&url).is_none() {
            return;
        }
        let image = match picture {
            Some(details::Content::Picture(w, h, bytes)) => {
                let pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&bytes, w, h);
                slint::Image::from_rgba8(pixels)
            }
            // Не повторяем запрос для недоступного кадра при каждом обновлении экрана.
            _ => slint::Image::default(),
        };
        self.cache.insert(url, image);
        self.revision = None;
    }

    fn paint(&mut self, files: &list::Files, range: Range<usize>) {
        for row in self.painted.clone().filter(|i| !range.contains(i)) {
            if let Some(mut data) = files.rows.row_data(row)
                && data.thumbnail.size().width > 0
            {
                data.thumbnail = slint::Image::default();
                files.rows.set_row_data(row, data);
            }
        }
        for row in range.clone() {
            if let Some(url) = files.get(row).and_then(Item::thumbnail_url)
                && let Some(image) = self.cache.get(url)
                && let Some(mut data) = files.rows.row_data(row)
                && data.thumbnail != *image
            {
                data.thumbnail = image.clone();
                files.rows.set_row_data(row, data);
            }
        }
        self.painted = range;
    }
}

impl Controller {
    pub(in crate::controller) fn flush_thumbnails(&mut self) {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        let files = &self.disk.files;
        let gallery = &mut self.disk.thumbnails;
        if self.view != View::Disk || !drive.get_grid() || drive.get_tab() != 0 || drive.get_adding() {
            if !gallery.painted.is_empty() || !gallery.tasks.is_empty() || !gallery.cache.is_empty() {
                gallery.paint(files, 0..0);
                gallery.reset();
            }
            return;
        }
        let start = drive.get_first_tile().max(0) as usize;
        let end = (start + drive.get_tile_count().clamp(0, 256) as usize).min(files.rows.row_count());
        let range = start..end;
        if gallery.painted == range && gallery.revision == Some(files.revision) {
            return;
        }
        gallery.revision = Some(files.revision);
        gallery.paint(files, range.clone());
        let urls = range.filter_map(|i| files.get(i).and_then(Item::thumbnail_url));
        let visible: HashSet<_> = urls.clone().collect();
        gallery.tasks.retain(|url, task| {
            if visible.contains(url.as_str()) {
                return true;
            }
            task.abort();
            false
        });
        if gallery.cache.len() > visible.len() + 64 {
            gallery.cache.retain(|url, _| visible.contains(url.as_str()));
        }
        for url in urls {
            if gallery.tasks.len() >= 4 {
                break;
            }
            if gallery.cache.contains_key(url) || gallery.tasks.contains_key(url) {
                continue;
            }
            let Some(owner) =
                self.settings.yandex_accounts.iter().find(|a| a.uid == self.settings.yandex_active).cloned()
            else {
                return;
            };
            let tx = self.ui_tx.clone();
            let accounts = self.accounts.clone();
            let generation = self.disk.generation;
            let link = url.to_owned();
            let task = self.rt.spawn(async move {
                let result = async {
                    let disk = accounts.disk(&owner).await.ok()?;
                    let bytes = disk.thumbnail(&link).await.ok()?;
                    tokio::task::spawn_blocking(move || details::decode(bytes, 320, 200)).await.ok()?.ok()
                }
                .await;
                let _ = tx.send(UiMsg::Disk(Message::Thumbnail(generation, link, result)));
            });
            gallery.tasks.insert(url.to_owned(), task.abort_handle());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnails_follow_items_after_sort_and_release_pixels_outside_viewport() {
        let mut files = list::Files::default();
        files.replace(
            ["a", "b"]
                .map(|name| {
                    serde_json::from_value(serde_json::json!({
                        "name": name, "type": "file", "path": format!("disk:/{name}"), "preview": name
                    }))
                    .unwrap()
                })
                .into(),
        );
        let mut gallery = Gallery::default();
        gallery.cache.insert("a".into(), slint::Image::from_rgba8(slint::SharedPixelBuffer::new(2, 1)));
        gallery.paint(&files, 0..1);
        assert_eq!(files.rows.row_data(0).unwrap().thumbnail.size().width, 2);
        files.toggle(0);
        assert_eq!(files.rows.row_data(0).unwrap().thumbnail.size().width, 2);
        files.sort_by(0);
        gallery.paint(&files, 0..2);
        assert_eq!(files.rows.row_data(0).unwrap().thumbnail.size().width, 0);
        assert_eq!(files.rows.row_data(1).unwrap().thumbnail.size().width, 2);
        gallery.paint(&files, 0..1);
        assert_eq!(files.rows.row_data(1).unwrap().thumbnail.size().width, 0);
        gallery.reset();
        assert!(gallery.cache.is_empty());
    }
}

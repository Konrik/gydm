//! Операции над личным Диском. Адрес из корзины нельзя использовать
//! для обычных изменений, а путь с Диска — для окончательного удаления.
use super::*;
use reqwest::header::RANGE;

pub const TRASH: &str = "trash:/";
const TEXT_LIMIT: usize = 64 * 1024;
const PICTURE_LIMIT: usize = 8 * 1024 * 1024;

pub enum Preview {
    Picture(Vec<u8>),
    Text(String),
}

fn trash_item(path: &str) -> bool {
    path.strip_prefix(TRASH).is_some_and(|name| {
        !matches!(name, "" | "." | "..") && !name.contains(['/', '\\']) && !name.chars().any(char::is_control)
    })
}

fn public_url(s: &str) -> bool {
    let Ok(url) = url::Url::parse(s) else { return false };
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && matches!(
            url.host_str(),
            Some(
                "disk.yandex.ru"
                    | "disk.yandex.com"
                    | "disk.360.yandex.ru"
                    | "disk.yandex.com.tr"
                    | "disk.yandex.kz"
                    | "disk.yandex.by"
                    | "yadi.sk"
                    | "yandex.ru"
                    | "disk.yandex.net"
            )
        )
        && url.path() != "/"
        && !s.chars().any(char::is_whitespace)
}

impl Item {
    pub fn shared_link(&self) -> Option<&str> {
        self.public_url.as_deref().filter(|s| public_url(s))
    }
}

impl Disk {
    pub async fn trash_contents(&self) -> Result<Vec<Item>> {
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        loop {
            let response = self
                .request(Method::GET, "/trash/resources")
                .query(&[("path", TRASH)])
                .query(&[("limit", PAGE), ("offset", entries.len())])
                .send()
                .await?;
            #[derive(Deserialize)]
            struct Root {
                #[serde(rename = "_embedded")]
                page: Page,
            }
            let page = check(response)?.json::<Root>().await?.page;
            let count = page.items.len();
            for item in page.items {
                // Яндекс добавляет уникальный суффикс к пути. Имя для показа
                // и origin_path не подходят для восстановления и удаления.
                if !trash_item(&item.path) || !seen.insert(item.path.clone()) {
                    return Err(invalid());
                }
                entries.push(item);
            }
            if page.total.map_or(count < PAGE, |n| entries.len() >= n) {
                return Ok(entries);
            }
            if count == 0 {
                return Err(invalid());
            }
        }
    }

    pub async fn restore(&self, path: &str) -> Result<()> {
        if !trash_item(path) {
            return Err(invalid());
        }
        let r = self
            .request(Method::PUT, "/trash/resources/restore")
            .query(&[("path", path), ("overwrite", "false")])
            .send()
            .await?;
        self.wait_for_operation(r).await
    }

    pub async fn delete_forever(&self, path: &str) -> Result<()> {
        // Без path этот запрос очистил бы всю корзину.
        if !trash_item(path) {
            return Err(invalid());
        }
        let r = self.request(Method::DELETE, "/trash/resources").query(&[("path", path)]).send().await?;
        self.wait_for_operation(r).await
    }

    pub async fn publish(&self, path: &str) -> Result<String> {
        if !valid_resource(path) {
            return Err(invalid());
        }
        let r = self.request(Method::PUT, "/resources/publish").query(&[("path", path)]).send().await?;
        self.wait_for_operation(r).await?;
        // href указывает на API. Скопировать пользователю можно только public_url.
        for delay in [0, 250, 750] {
            if delay != 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            let r = self
                .request(Method::GET, "/resources")
                .query(&[("path", path), ("fields", "path,public_url")])
                .send()
                .await?;
            let data: Value = check(r)?.json().await?;
            if data["path"] != path {
                return Err(invalid());
            }
            if let Some(link) = data["public_url"].as_str().filter(|s| public_url(s)) {
                return Ok(link.to_owned());
            }
        }
        Err(Error::other("Ссылка пока недоступна. Обновите папку и откройте «Поделиться» снова."))
    }

    pub async fn unpublish(&self, path: &str) -> Result<()> {
        if !valid_resource(path) {
            return Err(invalid());
        }
        let r = self.request(Method::PUT, "/resources/unpublish").query(&[("path", path)]).send().await?;
        self.wait_for_operation(r).await
    }

    async fn preview_bytes(&self, url: &str, limit: usize, text: bool) -> Result<Vec<u8>> {
        let mut req = self.http.get(url).timeout(Duration::from_secs(20));
        if text {
            req = req.header(RANGE, format!("bytes=0-{}", limit - 1));
        }
        let mut r = req.send().await.map_err(reqwest::Error::without_url)?;
        if !r.status().is_success() {
            return Err(Error::other("Яндекс не смог показать этот файл. Попробуйте скачать его."));
        }
        let mut buf = Vec::new();
        while let Some(chunk) = r.chunk().await.map_err(reqwest::Error::without_url)? {
            if text && buf.len() + chunk.len() >= limit {
                buf.extend_from_slice(&chunk[..limit - buf.len()]);
                break;
            }
            if buf.len() + chunk.len() > limit {
                return Err(Error::other("Слишком большое изображение для предпросмотра."));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    }

    async fn preview_image(&self, url: &str, limit: usize) -> Result<Vec<u8>> {
        let u = url::Url::parse(url).map_err(|_| invalid())?;
        let trusted = u.scheme() == "https"
            && u.username().is_empty()
            && u.password().is_none()
            && u.port().is_none()
            && u.host_str()
                .is_some_and(|s| [".yandex.ru", ".yandex.net", ".yandex.com"].iter().any(|suffix| s.ends_with(suffix)));
        if !trusted && !(cfg!(test) && u.host_str() == Some("127.0.0.1")) {
            return Err(invalid());
        }
        self.preview_bytes(url, limit, false).await
    }

    /// Сетка использует только миниатюры из списка. Не получаем ссылку на оригинал.
    pub async fn thumbnail(&self, url: &str) -> Result<Vec<u8>> {
        self.preview_image(url, 512 * 1024).await
    }

    pub async fn preview(&self, path: &str, size: Option<u64>) -> Result<Preview> {
        if !valid_resource(path) {
            return Err(invalid());
        }
        let ext = path.rsplit_once('.').map(|(_, s)| s.to_ascii_lowercase()).unwrap_or_default();
        if matches!(
            ext.as_str(),
            "txt"
                | "md"
                | "csv"
                | "json"
                | "log"
                | "srt"
                | "vtt"
                | "toml"
                | "yaml"
                | "yml"
                | "xml"
                | "ini"
                | "rs"
                | "js"
                | "py"
                | "css"
                | "html"
                | "tsv"
                | "ass"
        ) {
            if size == Some(0) {
                return Ok(Preview::Text("Файл пуст.".into()));
            }
            let href = self.href("/resources/download", path).await?;
            let bytes = self.preview_bytes(&href, TEXT_LIMIT + 1, true).await?;
            let truncated = bytes.len() > TEXT_LIMIT || size.is_some_and(|n| n > bytes.len() as u64);
            let bytes = &bytes[..bytes.len().min(TEXT_LIMIT)];
            if bytes.contains(&0) {
                return Err(Error::other("Файл не похож на текст в кодировке UTF-8."));
            }
            let mut text = String::from_utf8_lossy(bytes).trim_start_matches('\u{feff}').to_owned();
            if truncated {
                text.push_str("\n\n… Показано начало файла.");
            }
            return Ok(Preview::Text(text));
        }

        // Видео и документы никогда не скачиваем целиком для показа миниатюры.
        let r = self
            .request(Method::GET, "/resources")
            .query(&[
                ("path", path),
                ("preview_size", "1024x1024"),
                ("preview_crop", "false"),
                ("fields", "path,preview"),
            ])
            .send()
            .await?;
        let info: Value = check(r)?.json().await?;
        if info["path"] != path {
            return Err(invalid());
        }
        if let Some(url) = info["preview"].as_str()
            && let Ok(bytes) = self.preview_image(url, PICTURE_LIMIT).await
        {
            return Ok(Preview::Picture(bytes));
        }
        if matches!(ext.as_str(), "png" | "jpg" | "jpeg") && size.is_some_and(|n| n <= PICTURE_LIMIT as u64) {
            let href = self.href("/resources/download", path).await?;
            return Ok(Preview::Picture(self.preview_bytes(&href, PICTURE_LIMIT, false).await?));
        }
        Err(Error::other("У Яндекса нет миниатюры для этого файла. Его можно скачать на компьютер."))
    }
}

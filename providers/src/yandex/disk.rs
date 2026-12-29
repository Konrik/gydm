//! Личный Яндекс Диск. OAuth используется для Диска и профиля Яндекс ID. На серверы,
//! выдающие и принимающие байты, уходит одноразовая ссылка без Authorization.

use std::collections::{HashSet, VecDeque};

#[cfg(test)]
use std::sync::Arc;

use std::time::Duration;

mod actions;
mod upload;
pub use actions::{Preview, TRASH};
use gydm_core::provider::Ctx;
use gydm_core::settings::YandexAccount;
use gydm_core::{DirectUrl, Error, LinkKind, LinkRef, ProviderId, RemoteNode, Result, Tree};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Client, Method, RequestBuilder, Response};
use serde::Deserialize;
use serde_json::Value;
#[cfg(test)]
use tokio::fs;
pub use upload::{UploadPhase, UploadReport};

use super::PAGE;
use crate::util::{Counter, str_of, u64_of};

const API: &str = "https://cloud-api.yandex.net/v1/disk";
pub(super) const KEY_PREFIX: &str = "yandex-account:";
pub const ROOT: &str = "disk:/";
const TIMEOUT: Duration = Duration::from_secs(60);

pub struct Disk {
    http: Client,
    auth: HeaderValue,
    #[cfg(test)]
    api: Option<String>,
}

pub struct Profile {
    pub account: YandexAccount,
    pub used: u64,
    pub total: u64,
}

#[derive(Deserialize)]
pub struct Item {
    pub name: String,
    pub path: String,
    #[serde(rename = "type")]
    kind: Kind,
    pub size: Option<u64>,
    pub modified: Option<String>,
    pub origin_path: Option<String>,
    pub deleted: Option<String>,
    preview: Option<String>,
    public_url: Option<String>,
    md5: Option<String>,
    sha256: Option<String>,
    #[serde(rename = "_embedded")]
    page: Option<Page>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    File,
    Dir,
}

#[derive(Deserialize)]
struct Page {
    items: Vec<Item>,
    total: Option<usize>,
}

impl Item {
    /// Запрос уже приведён к нижнему регистру.
    pub fn matches_name(&self, query: &str) -> bool {
        query.is_empty() || self.name.to_lowercase().contains(query)
    }

    pub fn is_dir(&self) -> bool {
        matches!(self.kind, Kind::Dir)
    }

    /// Краткоживущая ссылка остаётся в памяти и не попадает в LinkRef.
    pub fn thumbnail_url(&self) -> Option<&str> {
        self.preview.as_deref().filter(|url| !self.is_dir() && !url.is_empty())
    }

    /// Сохраняется в очереди вместе с путём, без токена и временного href.
    pub fn link(&self, owner: &YandexAccount) -> LinkRef {
        LinkRef {
            provider: ProviderId::Yandex,
            url: format!("Яндекс Диск · {} · {}", owner.login, self.path),
            key: format!("{KEY_PREFIX}{}", owner.uid),
            base: self.path.clone(),
            kind: if self.is_dir() { LinkKind::Folder } else { LinkKind::File },
        }
    }

    fn file(self) -> RemoteNode {
        let mut node = RemoteNode::file(self.name, self.path, self.size);
        node.md5 = self.md5;
        node.sha256 = self.sha256;
        node
    }
}

fn check(response: Response) -> Result<Response> {
    let code = response.status().as_u16();
    let msg = match code {
        200..=299 => return Ok(response),
        401 => return Err(Error::NeedAccount("Токен Яндекса недействителен. Подключите аккаунт заново.".into())),
        403 => "Нет доступа. Проверьте права приложения на Яндекс Диск.",
        404 => "Файл или папка больше не доступны. Обновите список.",
        409 | 412 => "Конфликт имён или нет родительской папки. Файл не перезаписан.",
        413 => "Файл слишком большой для Яндекс Диска.",
        423 => "Файл занят. Повторите позже.",
        429 => "Слишком много запросов к Яндекс Диску. Повторите позже.",
        507 => "Не хватает места на Яндекс Диске.",
        _ => "Ошибка Яндекс Диска.",
    };
    Err(Error::Http { code, text: msg.into() })
}

#[derive(Clone, Copy)]
enum WriteStep {
    Folder,
    Link,
    Transfer,
}

// В ответе может быть HTML прокси, путь к файлу или временный URL. Показываем
// только короткий идентификатор ошибки Яндекса, без message и description.
async fn error_id(mut response: Response) -> Option<String> {
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if data.len() + chunk.len() > 8192 {
            return None;
        }
        data.extend_from_slice(&chunk);
    }
    let body: Value = serde_json::from_slice(&data).ok()?;
    let id = body["error"].as_str()?;
    (!id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .then(|| id.to_owned())
}

async fn check_write(response: Response, step: WriteStep) -> Result<Response> {
    let code = response.status().as_u16();
    if !(matches!(code, 403 | 423 | 429 | 507) || (code == 401 && matches!(step, WriteStep::Transfer))) {
        return check(response);
    }
    let id = tokio::time::timeout(Duration::from_secs(3), error_id(response)).await.ok().flatten();
    let detail = id.as_ref().map(|s| format!("({s}) ")).unwrap_or_default();
    if matches!(id.as_deref(), Some("DiskUploadTrafficLimitExceeded" | "DiskResourceUploadLimitExceededError")) {
        return Err(Error::Limit(format!("Яндекс ограничил объём загрузок {detail}— повторите позже.")));
    }
    let msg = match code {
        507 => "На Яндекс Диске не хватает места. Освободите место и повторите отправку.",
        429 => "Слишком много запросов к Яндекс Диску. Повторите позже.",
        423 => "Объект занят. Повторите позже.",
        _ => match step {
            WriteStep::Folder => {
                "Диск запретил создание папки. Проверьте доступ к папке и право cloud_api:disk.write. После изменения прав войдите через «+ Аккаунт»."
            }
            WriteStep::Link => {
                "Диск не выдал ссылку на загрузку. Проверьте право cloud_api:disk.write и доступ к папке. После изменения прав войдите через «+ Аккаунт»."
            }
            WriteStep::Transfer => {
                "Сервер загрузки отклонил файл и по новой ссылке. Проверьте соединение и настройки прокси, затем повторите отправку."
            }
        },
    };
    Err(Error::Http { code, text: format!("{detail}{msg}") })
}

fn invalid() -> Error {
    Error::Mismatch("Некорректный ответ Яндекс Диска.".into())
}

fn valid_resource(path: &str) -> bool {
    path.strip_prefix(ROOT).is_some_and(|tail| tail.split('/').all(|name| !matches!(name, "" | "." | "..")))
}

fn child(parent: &str, name: &str) -> Result<String> {
    if (parent != ROOT && !valid_resource(parent)) || matches!(name, "" | "." | "..") || name.contains('/') {
        return Err(Error::other("Недопустимый путь на Яндекс Диске."));
    }
    Ok(format!("{}/{name}", parent.trim_end_matches('/')))
}

impl Disk {
    pub fn new(http: Client, token: &str) -> Result<Self> {
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.~+/=".contains(&b)) {
            return Err(Error::NeedAccount("Не удалось прочитать ключ доступа. Войдите через Яндекс заново.".into()));
        }
        let mut auth = HeaderValue::from_str(&format!("OAuth {token}")).map_err(|_| invalid())?;
        auth.set_sensitive(true);
        Ok(Self {
            http,
            auth,
            #[cfg(test)]
            api: None,
        })
    }

    pub async fn for_account(ctx: &Ctx, uid: &str) -> Result<Self> {
        let missing = || Error::NeedAccount("Подключите исходный аккаунт Яндекс Диска в «Мои файлы».".into());
        let auth = ctx.auth.as_ref().ok_or_else(missing)?;
        let token = auth.yandex_token(uid).await.ok_or_else(missing)?;
        Self::new(ctx.http.clone(), &token)
    }

    fn base_url(&self) -> &str {
        #[cfg(test)]
        if let Some(api) = self.api.as_deref() {
            return api;
        }
        API
    }

    fn request(&self, method: Method, endpoint: &str) -> RequestBuilder {
        let api = self.base_url();
        self.http.request(method, format!("{api}{endpoint}")).header(AUTHORIZATION, self.auth.clone()).timeout(TIMEOUT)
    }

    pub async fn profile(&self) -> Result<Profile> {
        let r: Value = check(self.request(Method::GET, "/").send().await?)?.json().await?;
        let user = &r["user"];
        let uid = u64_of(user, "uid").ok_or_else(invalid)?.to_string();
        let login = str_of(user, "login").filter(|s| !s.is_empty()).unwrap_or(&uid).to_owned();
        Ok(Profile {
            account: YandexAccount { uid, login },
            used: u64_of(&r, "used_space").unwrap_or_default(),
            total: u64_of(&r, "total_space").unwrap_or_default(),
        })
    }

    /// Портрет необязателен. Сбой Яндекс ID не должен задерживать список файлов.
    pub async fn avatar(&self, uid: &str) -> Option<Vec<u8>> {
        self.fetch_avatar(uid, "https://login.yandex.ru/info", "https://avatars.yandex.net/get-yapic").await
    }

    async fn fetch_avatar(&self, uid: &str, info: &str, images: &str) -> Option<Vec<u8>> {
        const LIMIT: usize = 256 * 1024;
        let timeout = Duration::from_secs(8);
        let identity: Value = self
            .http
            .get(info)
            .header(AUTHORIZATION, self.auth.clone())
            .query(&[("format", "json")])
            .timeout(timeout)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        if u64_of(&identity, "id")?.to_string() != uid || identity["is_avatar_empty"] == true {
            return None;
        }
        let id = str_of(&identity, "default_avatar_id")?;
        if id.is_empty() || !id.bytes().all(|c| c.is_ascii_alphanumeric() || b"/_-".contains(&c)) {
            return None;
        }
        // На CDN токен не отправляем.
        let mut r = self
            .http
            .get(format!("{images}/{id}/islands-75"))
            .timeout(timeout)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        let mut bytes = Vec::new();
        while let Some(part) = r.chunk().await.ok()? {
            if bytes.len() + part.len() > LIMIT {
                return None;
            }
            bytes.extend_from_slice(&part);
        }
        (bytes.starts_with(b"\xff\xd8\xff") || bytes.starts_with(b"\x89PNG")).then_some(bytes)
    }

    async fn resource(&self, path: &str, offset: usize) -> Result<Item> {
        if !path.starts_with(ROOT) {
            return Err(invalid());
        }
        let request = self
            .request(Method::GET, "/resources")
            .query(&[("path", path), ("sort", "name")])
            .query(&[("preview_size", "320x200"), ("preview_crop", "false")])
            .query(&[("limit", PAGE), ("offset", offset)]);
        let item: Item = check(request.send().await?)?.json().await?;
        if item.path != path {
            return Err(invalid());
        }
        Ok(item)
    }

    pub async fn check_read(&self) -> Result<()> {
        self.resource(ROOT, 0).await.map(|_| ())
    }

    async fn contents(&self, mut root: Item) -> Result<Vec<Item>> {
        let mut entries = Vec::new();
        loop {
            let page = root.page.take().ok_or_else(invalid)?;
            let count = page.items.len();
            for item in page.items {
                if child(&root.path, &item.name)? != item.path {
                    return Err(invalid());
                }
                entries.push(item);
            }
            if page.total.map_or(count < PAGE, |n| entries.len() >= n) {
                break;
            }
            if count == 0 {
                return Err(invalid());
            }
            root = self.resource(&root.path, entries.len()).await?;
        }
        Ok(entries)
    }

    /// Панель показывает только текущую папку. Дерево читается при скачивании.
    pub async fn browse(&self, path: &str) -> Result<Vec<Item>> {
        let mut items = self.contents(self.resource(path, 0).await?).await?;
        items.sort_by_key(|it| !it.is_dir());
        Ok(items)
    }

    /// Яндекс возвращает файлы и каталоги вместе только при чтении папок.
    /// Начинаем с уже известных подпапок. Выдаём результаты по мере обхода.
    pub async fn search_in_folders(
        &self,
        roots: Vec<String>,
        query: &str,
        mut emit: impl FnMut(usize, Vec<Item>),
    ) -> Result<()> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Ok(());
        }
        let mut seen = HashSet::new();
        let mut queue = VecDeque::from(roots);
        while let Some(path) = queue.pop_front() {
            if !seen.insert(path.clone()) {
                continue;
            }
            let mut items = self.browse(&path).await?;
            queue.extend(items.iter().filter(|it| it.is_dir()).map(|it| it.path.clone()));
            items.retain(|it| it.matches_name(&query));
            emit(seen.len(), items);
        }
        Ok(())
    }

    pub(super) async fn tree(&self, ctx: &Ctx, path: &str) -> Result<Tree> {
        ctx.set_status("Читаю Яндекс Диск…");
        let root = ctx.guard(self.resource(path, 0)).await?;
        let name = root.name.clone();
        let single_file = !root.is_dir();
        let items = if single_file { vec![root.file()] } else { self.fill(ctx, root, &mut Counter::default()).await? };
        Ok(Tree { name, single_file, items, note: None })
    }

    async fn fill(&self, ctx: &Ctx, root: Item, count: &mut Counter) -> Result<Vec<RemoteNode>> {
        let entries = tokio::select! {
            _ = ctx.cancel.cancelled() => return Err(Error::Cancelled),
            r = self.contents(root) => r?,
        };
        let mut nodes = Vec::with_capacity(entries.len());
        for item in entries {
            ctx.check_cancel()?;
            if item.is_dir() {
                count.dirs += 1;
                ctx.set_status(count.text());
                let sub = ctx.guard(self.resource(&item.path, 0)).await?;
                let children = Box::pin(self.fill(ctx, sub, count)).await?;
                nodes.push(RemoteNode::dir(item.name, item.path, children));
            } else {
                count.files += 1;
                nodes.push(item.file());
            }
        }
        Ok(nodes)
    }

    async fn href(&self, endpoint: &str, path: &str) -> Result<String> {
        let mut request = self.request(Method::GET, endpoint).query(&[("path", path)]);
        let upload = endpoint == "/resources/upload";
        if upload {
            request = request.query(&[("overwrite", false)]);
        }
        let response = request.send().await?;
        let response = if upload { check_write(response, WriteStep::Link).await? } else { check(response)? };
        let body: Value = response.json().await?;
        let href = str_of(&body, "href").ok_or_else(invalid)?;
        let url = url::Url::parse(href).map_err(|_| invalid())?;
        if url.scheme() != "https" && !(cfg!(test) && url.host_str() == Some("127.0.0.1")) {
            return Err(invalid());
        }
        Ok(href.into())
    }

    pub(super) async fn download(&self, path: &str) -> Result<DirectUrl> {
        Ok(DirectUrl::get(self.href("/resources/download", path).await?))
    }

    pub async fn create_folder(&self, parent: &str, name: &str) -> Result<()> {
        let path = child(parent, name.trim())?;
        let response = self.request(Method::PUT, "/resources").query(&[("path", &path)]).send().await?;
        if response.status() == 409 {
            return Err(Error::other(
                "Имя уже занято или папка больше недоступна. Выберите другое имя или обновите список.",
            ));
        }
        check_write(response, WriteStep::Folder).await?;
        Ok(())
    }

    /// Переименование — перемещение внутри одной папки. Запись поверх чужих данных запрещена.
    pub async fn transfer(&self, from: &str, parent: &str, name: &str, copy: bool) -> Result<()> {
        let target = child(parent, name)?;
        if !valid_resource(from) {
            return Err(Error::other("Выберите файл или папку на Диске."));
        }
        if target == from {
            return Err(Error::other("Выберите другую папку или другое имя."));
        }
        if target.strip_prefix(from).is_some_and(|s| s.starts_with('/')) {
            return Err(Error::other("Папку нельзя перенести или скопировать внутрь неё самой."));
        }
        let endpoint = if copy { "/resources/copy" } else { "/resources/move" };
        let response = self
            .request(Method::POST, endpoint)
            .query(&[("from", from), ("path", target.as_str()), ("overwrite", "false")])
            .send()
            .await?;
        self.wait_for_operation(response).await
    }

    pub async fn trash(&self, path: &str) -> Result<()> {
        if !valid_resource(path) {
            return Err(Error::other("Выберите файл или папку на Диске."));
        }
        let response = self
            .request(Method::DELETE, "/resources")
            .query(&[("path", path), ("permanently", "false")])
            .send()
            .await?;
        self.wait_for_operation(response).await
    }

    async fn wait_for_operation(&self, response: Response) -> Result<()> {
        let response = check(response)?;
        if response.status() != 202 {
            return Ok(());
        }
        let operation: Value = response.json().await?;
        // Всегда строим запрос к своему API. Не отправляем токен на произвольный href.
        let endpoint = str_of(&operation, "href")
            .and_then(|s| s.strip_prefix(self.base_url()))
            .filter(|s| {
                s.strip_prefix("/operations/")
                    .is_some_and(|id| !id.is_empty() && !id.contains(['/', '?', '#']) && id != ".." && id != ".")
            })
            .ok_or_else(invalid)?;
        let poll = async {
            let mut delay = Duration::from_millis(300);
            loop {
                let status: Value = check(self.request(Method::GET, endpoint).send().await?)?.json().await?;
                match str_of(&status, "status") {
                    Some("success") => return Ok(()),
                    Some("in-progress") => {
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(Duration::from_secs(3));
                    }
                    Some("failed") => return Err(Error::other("Яндекс Диск не смог завершить операцию.")),
                    _ => return Err(invalid()),
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(120), poll)
            .await
            .map_err(|_| Error::other("Диск ещё обрабатывает запрос. Обновите список позже."))?
    }
}

#[cfg(test)]
mod tests;

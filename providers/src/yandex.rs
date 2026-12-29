//! Яндекс Диск.
//!
//! Список: `v1/disk/public/resources?public_key=…&path=…&limit=200&offset=…`, файлы в
//! `_embedded.items`, всего — `_embedded.total`. Прямая ссылка: `…/resources/download`
//! возвращает `href`; запрашиваем заново перед каждой попыткой.

pub mod disk;

use async_trait::async_trait;
use gydm_core::provider::{Ctx, Provider};
use gydm_core::{DirectUrl, Error, LinkKind, LinkRef, ProviderId, RemoteFile, RemoteNode, Result, Tree};
use serde_json::Value;
use url::Url;

use crate::util::{Counter, esc, str_of, u64_of, unescape};

const API: &str = "https://cloud-api.yandex.net/v1/disk/public/resources";
const PAGE: usize = 200;

pub struct Yandex {
    api: String,
    account_listings: tokio::sync::Semaphore,
}

impl Default for Yandex {
    fn default() -> Self {
        Yandex { api: API.into(), account_listings: tokio::sync::Semaphore::new(3) }
    }
}

impl Yandex {
    /// Для тестов — свой адрес API.
    pub fn with_api(api: impl Into<String>) -> Self {
        Yandex { api: api.into(), ..Self::default() }
    }

    fn is_host(host: &str) -> bool {
        let h = host.trim_start_matches("www.");
        h == "yadi.sk" || h.starts_with("disk.yandex.") || h.starts_with("disk.360.yandex.")
    }

    async fn resource(&self, ctx: &Ctx, key: &str, path: &str, offset: usize) -> Result<Value> {
        let mut u = format!("{}?public_key={}&limit={PAGE}&offset={offset}", self.api, esc(key));
        if !path.is_empty() {
            u.push_str("&path=");
            u.push_str(&esc(path));
        }
        ctx.get_json(&u).await
    }

    /// Все элементы папки, страницами по 200.
    async fn items(&self, ctx: &Ctx, key: &str, path: &str, first: Option<Value>) -> Result<Vec<Value>> {
        let mut all = Vec::new();
        let mut offset = 0usize;
        let mut page = first;
        loop {
            let r = match page.take() {
                Some(p) => p,
                None => self.resource(ctx, key, path, offset).await?,
            };
            let emb = r.get("_embedded").cloned().unwrap_or(Value::Null);
            let items = emb.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
            let n = items.len();
            all.extend(items);
            offset += n;
            let total = u64_of(&emb, "total").map(|v| v as usize);
            if total.map_or(n < PAGE, |t| offset >= t) || n == 0 {
                break;
            }
        }
        Ok(all)
    }

    fn fill<'a>(
        &'a self,
        ctx: &'a Ctx,
        key: &'a str,
        path: &'a str,
        first: Option<Value>,
        cnt: &'a mut Counter,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<Vec<RemoteNode>>> + Send + 'a>> {
        Box::pin(async move {
            let mut out = Vec::new();
            for it in self.items(ctx, key, path, first).await? {
                ctx.check_cancel()?;
                let name = str_of(&it, "name").unwrap_or("_").to_string();
                let ipath = str_of(&it, "path").unwrap_or("").to_string();
                if str_of(&it, "type") == Some("dir") {
                    cnt.dirs += 1;
                    ctx.set_status(cnt.text());
                    let kids = self.fill(ctx, key, &ipath, None, cnt).await?;
                    out.push(RemoteNode::dir(name, ipath, kids));
                } else {
                    cnt.files += 1;
                    out.push(file_node(&it, name, ipath));
                }
            }
            Ok(out)
        })
    }
}

fn file_node(it: &Value, name: String, remote: String) -> RemoteNode {
    let mut n = RemoteNode::file(name, remote, u64_of(it, "size"));
    n.md5 = str_of(it, "md5").map(String::from);
    n.sha256 = str_of(it, "sha256").map(String::from);
    n
}

#[async_trait]
impl Provider for Yandex {
    fn id(&self) -> ProviderId {
        ProviderId::Yandex
    }

    /// `disk.yandex.ru/d/…`, `/i/…`, `yadi.sk/…`; ссылка может вести внутрь папки
    /// (`/d/ключ/Подпапка`) — хвост становится `path`.
    fn parse(&self, url: &Url) -> Option<LinkRef> {
        let host = url.host_str()?;
        if !Self::is_host(host) {
            return None;
        }
        let segs: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
        let (key, base) = if segs.len() >= 2 && (segs[0] == "d" || segs[0] == "i") {
            let key = format!("{}://{}/{}/{}", url.scheme(), host, segs[0], segs[1]);
            let rest = segs[2..].join("/");
            let base = if rest.is_empty() { String::new() } else { format!("/{}", unescape(&rest)) };
            (key, base)
        } else if !segs.is_empty() {
            (url.as_str().to_string(), String::new())
        } else {
            return None;
        };
        Some(LinkRef { provider: ProviderId::Yandex, url: url.to_string(), key, base, kind: LinkKind::Unknown })
    }

    async fn list(&self, ctx: &Ctx, link: &LinkRef) -> Result<Tree> {
        if let Some(uid) = link.key.strip_prefix(disk::KEY_PREFIX) {
            // Выбор всей папки галочками может создать сотни заданий одновременно.
            let _permit = tokio::select! {
                _ = ctx.cancel.cancelled() => return Err(Error::Cancelled),
                permit = self.account_listings.acquire() => permit.map_err(|_| Error::Cancelled)?,
            };
            let disk = disk::Disk::for_account(ctx, uid).await?;
            return disk.tree(ctx, &link.base).await;
        }
        ctx.set_status("Открываю ссылку…");
        let root = match self.resource(ctx, &link.key, &link.base, 0).await {
            Ok(r) => r,
            Err(Error::Http { code: 403 | 404, .. }) => {
                return Err(Error::LinkNotFound(
                    "Ссылка не найдена: она удалена, неправильная или закрыта паролем.".into(),
                ));
            }
            Err(e) => return Err(e),
        };
        let name = str_of(&root, "name").unwrap_or("Яндекс Диск").to_string();
        if str_of(&root, "type") == Some("file") {
            // ссылка на один файл: path пустой, если ссылка не вела внутрь папки
            let remote = link.base.clone();
            return Ok(Tree {
                name: name.clone(),
                single_file: true,
                items: vec![file_node(&root, name, remote)],
                note: None,
            });
        }
        let mut cnt = Counter::default();
        let items = self.fill(ctx, &link.key, &link.base, Some(root), &mut cnt).await?;
        Ok(Tree { name, single_file: false, items, note: None })
    }

    async fn resolve(&self, ctx: &Ctx, link: &LinkRef, file: &RemoteFile) -> Result<DirectUrl> {
        if let Some(uid) = link.key.strip_prefix(disk::KEY_PREFIX) {
            let disk = disk::Disk::for_account(ctx, uid).await?;
            return ctx.guard(disk.download(&file.remote)).await;
        }
        let mut u = format!("{}/download?public_key={}", self.api, esc(&link.key));
        if !file.remote.is_empty() {
            u.push_str("&path=");
            u.push_str(&esc(&file.remote));
        }
        let r = ctx.get_json(&u).await?;
        let href = str_of(&r, "href").ok_or_else(|| Error::Mismatch("Яндекс не дал ссылку на файл".into()))?;
        Ok(DirectUrl::get(href))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Option<LinkRef> {
        Yandex::default().parse(&gydm_core::provider::normalize_input(s).unwrap())
    }

    #[test]
    fn parses_links() {
        let l = p("https://disk.yandex.ru/d/AbCd123").unwrap();
        assert_eq!(l.key, "https://disk.yandex.ru/d/AbCd123");
        assert_eq!(l.base, "");
        let l = p("disk.yandex.ru/d/AbCd123/%D0%9F%D0%B0%D0%BF%D0%BA%D0%B0/1").unwrap();
        assert_eq!(l.key, "https://disk.yandex.ru/d/AbCd123");
        assert_eq!(l.base, "/Папка/1");
        let l = p(" \"https://yadi.sk/i/xyz\" ").unwrap();
        assert_eq!(l.key, "https://yadi.sk/i/xyz");
        assert!(p("https://disk.yandex.com/d/q").is_some());
        assert!(p("https://disk.360.yandex.ru/d/q").is_some());
        assert!(p("https://cloud.mail.ru/public/a/b").is_none());
        assert!(p("https://yandex.ru/").is_none());
    }
}

//! Облако Mail.ru — перенос из `reference/mailru_loader.bat`.
//!
//! Список: сначала `api/v4/public/list`, при неудаче — `api/v2/folder`; ответ бывает
//! внутри `body`, папка узнаётся по `type`/`kind` или по полю `count`. Страницы по 500.
//! Прямая ссылка: сервер из `api/v2/dispatcher` → `weblink_get[0].url` + weblink файла,
//! каждая часть пути экранируется. Нужны браузерный User-Agent и Referer.

use std::sync::Mutex;

use async_trait::async_trait;
use gydm_core::provider::{Ctx, Provider, Request};
use gydm_core::{DirectUrl, Error, LinkKind, LinkRef, ProviderId, RemoteFile, RemoteNode, Result, Tree};
use serde_json::Value;
use url::Url;

use crate::util::{Counter, esc_path, str_of, u64_of, unescape, unwrap_body};

const API: &str = "https://cloud.mail.ru/api";
const PAGE: usize = 500;
pub const UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0 Safari/537.36";
const REFERER: &str = "https://cloud.mail.ru/";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListApi {
    V4,
    V2,
}

pub struct MailRu {
    api: String,
}

impl Default for MailRu {
    fn default() -> Self {
        MailRu { api: API.into() }
    }
}

struct Listing<'a> {
    p: &'a MailRu,
    ctx: &'a Ctx,
    /// Какой API ответил: дальше спрашиваем только его.
    api: Mutex<Option<ListApi>>,
}

impl MailRu {
    pub fn with_api(api: impl Into<String>) -> Self {
        MailRu { api: api.into() }
    }

    fn req(&self, url: String) -> Request {
        Request::get(url).header("User-Agent", UA).header("Referer", REFERER)
    }

    /// Адрес сервера, с которого Mail.ru сейчас отдаёт файлы по публичным ссылкам.
    async fn download_base(&self, ctx: &Ctx) -> Result<String> {
        let d = unwrap_body(ctx.api_json(self.req(format!("{}/v2/dispatcher", self.api))).await?);
        let u = d
            .get("weblink_get")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|x| str_of(x, "url"))
            .ok_or_else(|| Error::Mismatch("Mail.ru не дал адрес для скачивания".into()))?;
        Ok(u.trim_end_matches('/').to_string())
    }
}

impl Listing<'_> {
    /// Содержимое публичной папки. Mail.ru меняет API, поэтому пробуем новый (v4), а если
    /// не вышло — старый (v2).
    async fn folder(&self, weblink: &str, offset: usize) -> Result<Value> {
        let q = format!("weblink={}&offset={offset}&limit={PAGE}", esc_path(weblink));
        let api = *self.api.lock().unwrap();
        if api != Some(ListApi::V2) {
            let url = format!("{}/v4/public/list?{q}&sort=name&order=asc&version=4", self.p.api);
            match self.ctx.api_json(self.p.req(url)).await {
                Ok(r) => {
                    let r = unwrap_body(r);
                    if r.get("list").is_some_and(|l| !l.is_null())
                        || str_of(&r, "type").is_some()
                        || str_of(&r, "kind").is_some()
                    {
                        *self.api.lock().unwrap() = Some(ListApi::V4);
                        return Ok(r);
                    }
                    if api == Some(ListApi::V4) {
                        return Err(Error::Mismatch("Mail.ru вернул непонятный ответ".into()));
                    }
                }
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(e) if api == Some(ListApi::V4) => return Err(e),
                Err(e) => tracing::debug!("v4 не ответил ({e}), пробую v2"),
            }
        }
        let url = format!("{}/v2/folder?{q}&api=2&email=anonym&x-email=anonym", self.p.api);
        let r = unwrap_body(self.ctx.api_json(self.p.req(url)).await?);
        *self.api.lock().unwrap() = Some(ListApi::V2);
        Ok(r)
    }

    async fn items(&self, weblink: &str, first: Option<Value>) -> Result<Vec<Value>> {
        let mut all: Vec<Value> = Vec::new();
        let mut page = first;
        loop {
            let r = match page.take() {
                Some(p) => p,
                None => self.folder(weblink, all.len()).await?,
            };
            let list: Vec<Value> = r
                .get("list")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|x| !x.is_null())
                .collect();
            let n = list.len();
            all.extend(list);
            let total = r.get("count").filter(|c| c.is_object()).map(count_total);
            if n == 0 {
                break;
            }
            match total {
                Some(t) => {
                    if all.len() >= t {
                        break;
                    }
                }
                None if n < PAGE => break,
                None => {}
            }
        }
        Ok(all)
    }

    fn fill<'a>(
        &'a self,
        weblink: &'a str,
        first: Option<Value>,
        cnt: &'a mut Counter,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<Vec<RemoteNode>>> + Send + 'a>> {
        Box::pin(async move {
            let mut out = Vec::new();
            for it in self.items(weblink, first).await? {
                self.ctx.check_cancel()?;
                let name = str_of(&it, "name").unwrap_or("_").to_string();
                let wl = child_weblink(&it, weblink, &name);
                if is_dir(&it) {
                    cnt.dirs += 1;
                    self.ctx.set_status(cnt.text());
                    let empty = it.get("count").filter(|c| c.is_object()).is_some_and(|c| count_total(c) == 0);
                    let kids = if empty { Vec::new() } else { self.fill(&wl, None, cnt).await? };
                    out.push(RemoteNode::dir(name, wl, kids));
                } else {
                    cnt.files += 1;
                    out.push(RemoteNode::file(name, wl, u64_of(&it, "size")));
                }
            }
            Ok(out)
        })
    }
}

fn count_total(c: &Value) -> usize {
    (u64_of(c, "folders").unwrap_or(0) + u64_of(c, "files").unwrap_or(0)) as usize
}

fn is_dir(it: &Value) -> bool {
    let t = str_of(it, "type").or_else(|| str_of(it, "kind"));
    match t {
        Some("file") => false,
        Some(_) => true,
        None => it.get("count").is_some_and(|c| !c.is_null()),
    }
}

fn child_weblink(it: &Value, parent: &str, name: &str) -> String {
    match str_of(it, "weblink") {
        Some(w) => w.trim_matches('/').to_string(),
        None => format!("{parent}/{name}"),
    }
}

#[async_trait]
impl Provider for MailRu {
    fn id(&self) -> ProviderId {
        ProviderId::MailRu
    }

    /// Из «https://cloud.mail.ru/public/h8cv/LyJb6TFAj/Папка» достаёт «h8cv/LyJb6TFAj/Папка».
    fn parse(&self, url: &Url) -> Option<LinkRef> {
        let host = url.host_str()?.trim_start_matches("www.");
        if host != "cloud.mail.ru" {
            return None;
        }
        let path = url.path();
        let idx = path.find("/public/")?;
        let weblink = unescape(&path[idx + "/public/".len()..]).trim_matches('/').to_string();
        if weblink.split('/').filter(|s| !s.is_empty()).count() < 2 {
            return None;
        }
        Some(LinkRef {
            provider: ProviderId::MailRu,
            url: url.to_string(),
            key: weblink,
            base: String::new(),
            kind: LinkKind::Unknown,
        })
    }

    async fn list(&self, ctx: &Ctx, link: &LinkRef) -> Result<Tree> {
        ctx.set_status("Открываю ссылку…");
        let l = Listing { p: self, ctx, api: Mutex::new(None) };
        let root = match l.folder(&link.key, 0).await {
            Ok(r) => r,
            Err(Error::Http { code: code @ (400 | 403 | 404), .. }) => {
                return Err(Error::LinkNotFound(format!(
                    "Ссылка не открылась (код {code}): она удалена, неправильная или доступ закрыт."
                )));
            }
            Err(e) => return Err(e),
        };
        let name = str_of(&root, "name")
            .map(String::from)
            .unwrap_or_else(|| link.key.rsplit('/').next().unwrap_or("Облако").to_string());
        if !is_dir(&root) {
            return Ok(Tree {
                name: name.clone(),
                single_file: true,
                items: vec![RemoteNode::file(name, link.key.clone(), u64_of(&root, "size"))],
                note: None,
            });
        }
        let mut cnt = Counter::default();
        let items = l.fill(&link.key, Some(root), &mut cnt).await?;
        let api = match *l.api.lock().unwrap() {
            Some(ListApi::V4) => "v4",
            _ => "v2",
        };
        tracing::info!("Mail.ru: список через API {api}: папок {}, файлов {}", cnt.dirs, cnt.files);
        Ok(Tree { name, single_file: false, items, note: None })
    }

    async fn resolve(&self, ctx: &Ctx, _link: &LinkRef, file: &RemoteFile) -> Result<DirectUrl> {
        let base = self.download_base(ctx).await?;
        Ok(DirectUrl::get(format!("{base}/{}", esc_path(&file.remote)))
            .header("User-Agent", UA)
            .header("Referer", REFERER))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Option<LinkRef> {
        MailRu::default().parse(&gydm_core::provider::normalize_input(s).unwrap())
    }

    #[test]
    fn parses_links() {
        assert_eq!(p("https://cloud.mail.ru/public/EZed/BJ9WHP2LU").unwrap().key, "EZed/BJ9WHP2LU");
        assert_eq!(
            p("cloud.mail.ru/public/h8cv/LyJb6TFAj/%D0%9F%D0%B0%D0%BF%D0%BA%D0%B0/").unwrap().key,
            "h8cv/LyJb6TFAj/Папка"
        );
        assert!(p("https://cloud.mail.ru/public/onlyone").is_none());
        assert!(p("https://cloud.mail.ru/home/a/b").is_none());
    }

    #[test]
    fn dir_detection() {
        assert!(is_dir(&serde_json::json!({"type": "folder"})));
        assert!(!is_dir(&serde_json::json!({"kind": "file"})));
        assert!(is_dir(&serde_json::json!({"count": {"files": 1}})));
        assert!(!is_dir(&serde_json::json!({"size": 3})));
    }
}

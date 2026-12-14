//! Dropbox.
//!
//! Без аккаунта: файл — та же ссылка с `dl=1` (докачка работает), папка — один ZIP целиком
//! (без выбора файлов и без докачки) с распаковкой по желанию. С аккаунтом: дерево через
//! `files/list_folder` с параметром `shared_link`, файл — `sharing/get_shared_link_file`.
//!
//! Dropbox Transfer (`dropbox.com/transfer/…`, короткие `dropbox.com/t/…`) — отдельная служба
//! без открытого API: список и ссылки берём у тех же методов, что вызывает её страница
//! (`/2/file_transfers/files/…_logged_out`). Файл качается по прямой ссылке, папка — только
//! одним ZIP без докачки (частями Dropbox отдаёт лишь отдельные файлы).

use async_trait::async_trait;
use gydm_core::provider::{Ctx, Provider, Request};
use gydm_core::{DirectUrl, Error, HttpMethod, LinkKind, LinkRef, ProviderId, RemoteFile, RemoteNode, Result, Tree};
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE};
use serde_json::{Value, json};
use url::Url;

use crate::gdrive::disposition_name;
use crate::util::{Counter, str_of, u64_of, unescape};

const API: &str = "https://api.dropboxapi.com/2";
const CONTENT: &str = "https://content.dropboxapi.com/2";
const WEB: &str = "https://www.dropbox.com";
/// Особый `remote` для ZIP всей папки.
pub const ZIP: &str = ":zip:";
/// `remote` файла из Dropbox Transfer: `transfer:<id передачи>:<id файла>`.
const TRANSFER: &str = "transfer:";
/// То же для папки из передачи — она скачивается ZIP-архивом.
const TRANSFER_ZIP: &str = "transfer-zip:";

pub struct Dropbox {
    api: String,
    content: String,
    web: String,
}

impl Default for Dropbox {
    fn default() -> Self {
        Dropbox { api: API.into(), content: CONTENT.into(), web: WEB.into() }
    }
}

pub fn zip_note() -> String {
    "Папка Dropbox без аккаунта скачивается одним ZIP-архивом: без выбора файлов и без докачки. \
     Подключи аккаунт Dropbox, чтобы выбирать файлы и докачивать."
        .into()
}

/// Ссылка для скачивания: та же, но с `dl=1`.
pub fn direct_link(url: &str) -> String {
    let Ok(mut u) = Url::parse(url) else { return url.to_string() };
    let pairs: Vec<(String, String)> = u
        .query_pairs()
        .filter(|(k, _)| k != "dl" && k != "raw")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut q = u.query_pairs_mut();
        q.clear();
        for (k, v) in &pairs {
            q.append_pair(k, v);
        }
        q.append_pair("dl", "1");
    }
    u.to_string()
}

/// JSON для заголовка `Dropbox-API-Arg`: только ASCII, остальное — `\uXXXX`.
pub fn header_json(v: &Value) -> String {
    let s = v.to_string();
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let mut buf = [0u16; 2];
            for u in ch.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{u:04x}"));
            }
        }
    }
    out
}

fn link_name(url: &str) -> String {
    let u = Url::parse(url).ok();
    let last = u
        .as_ref()
        .and_then(|u| u.path_segments())
        .and_then(|mut s| s.rfind(|x| !x.is_empty()).map(String::from))
        .unwrap_or_else(|| "Dropbox".into());
    unescape(&last)
}

impl Dropbox {
    pub fn with_hosts(api: &str, content: &str) -> Self {
        Dropbox { api: api.into(), content: content.into(), web: WEB.into() }
    }

    /// Свой адрес сайта (для Dropbox Transfer) — в тестах.
    pub fn with_web(mut self, web: &str) -> Self {
        self.web = web.trim_end_matches('/').into();
        self
    }

    async fn rpc(&self, ctx: &Ctx, token: &str, method: &str, body: Value) -> Result<Value> {
        let req = Request::post(format!("{}/{method}", self.api), body.to_string())
            .header("Authorization", &format!("Bearer {token}"))
            .header("Content-Type", "application/json");
        match ctx.api_json(req).await {
            Err(Error::Http { code: 409, text }) => {
                if text.contains("not_found") || text.contains("shared_link") {
                    Err(Error::LinkNotFound("Ссылка не открылась: она удалена, неправильная или доступ закрыт.".into()))
                } else {
                    Err(Error::Other(format!("Dropbox: {text}")))
                }
            }
            other => other,
        }
    }

    fn fill<'a>(
        &'a self,
        ctx: &'a Ctx,
        token: &'a str,
        link: &'a str,
        path: &'a str,
        cnt: &'a mut Counter,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<Vec<RemoteNode>>> + Send + 'a>> {
        Box::pin(async move {
            let mut out = Vec::new();
            let mut r = self
                .rpc(
                    ctx,
                    token,
                    "files/list_folder",
                    json!({"path": path, "shared_link": {"url": link}, "limit": 2000}),
                )
                .await?;
            loop {
                for e in r.get("entries").and_then(Value::as_array).cloned().unwrap_or_default() {
                    ctx.check_cancel()?;
                    let name = str_of(&e, "name").unwrap_or("_").to_string();
                    let child = format!("{}/{}", path.trim_end_matches('/'), name);
                    match str_of(&e, ".tag") {
                        Some("folder") => {
                            cnt.dirs += 1;
                            ctx.set_status(cnt.text());
                            let kids = self.fill(ctx, token, link, &child, cnt).await?;
                            out.push(RemoteNode::dir(name, child, kids));
                        }
                        Some("file") => {
                            cnt.files += 1;
                            out.push(RemoteNode::file(name, child, u64_of(&e, "size")));
                        }
                        _ => {}
                    }
                }
                if r.get("has_more").and_then(Value::as_bool) != Some(true) {
                    break;
                }
                let cursor = str_of(&r, "cursor").unwrap_or("").to_string();
                r = self.rpc(ctx, token, "files/list_folder/continue", json!({"cursor": cursor})).await?;
            }
            Ok(out)
        })
    }

    /// Имя и размер файла по ссылке без аккаунта — запрос первого байта.
    async fn probe(&self, ctx: &Ctx, url: &str) -> Result<(Option<String>, Option<u64>)> {
        let d = direct_link(url);
        let resp = ctx.guard(async { Ok(ctx.http.get(&d).header(RANGE, "bytes=0-0").send().await?) }).await?;
        let code = resp.status().as_u16();
        if matches!(code, 400 | 403 | 404 | 410) {
            return Err(Error::LinkNotFound(
                "Ссылка не открылась: она удалена, неправильная или доступ закрыт.".into(),
            ));
        }
        if code == 429 || code == 460 || code == 509 {
            return Err(Error::Limit("Dropbox: превышен лимит скачиваний по этой ссылке. Повторю позже.".into()));
        }
        if code >= 400 {
            return Err(Error::Http { code, text: String::new() });
        }
        let h = resp.headers();
        let ctype = h.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
        if ctype.starts_with("text/html") {
            return Err(Error::LinkNotFound(
                "Dropbox показал страницу вместо файла: ссылка закрыта, удалена или требует входа.".into(),
            ));
        }
        let name = h.get(CONTENT_DISPOSITION).and_then(|v| v.to_str().ok()).and_then(disposition_name);
        let size = if code == 206 {
            h.get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit('/').next())
                .and_then(|t| t.parse().ok())
        } else {
            h.get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok())
        };
        Ok((name, size))
    }

    /// Id передачи: из `/transfer/<id>` сразу, короткую `/t/<код>` открываем — Dropbox перенаправит.
    async fn transfer_id(&self, ctx: &Ctx, link: &LinkRef) -> Result<String> {
        let (kind, code) = transfer_parts(&link.key).ok_or_else(|| Error::LinkNotFound(transfer_gone()))?;
        if kind == "transfer" {
            return Ok(code);
        }
        let url = format!("{}/t/{code}", self.web);
        let resp = ctx.guard(async { Ok(ctx.http.head(&url).send().await?) }).await?;
        match transfer_parts(resp.url().as_str()) {
            Some(("transfer", id)) => Ok(id),
            _ => Err(Error::LinkNotFound(transfer_gone())),
        }
    }

    /// Метод страницы Dropbox Transfer. Защита от подделки запросов — та же метка в куке `t`
    /// и в заголовке `X-CSRF-Token`; входить не нужно.
    async fn transfer_rpc(&self, ctx: &Ctx, route: &str, body: Value) -> Result<Value> {
        let tok = csrf_token();
        let req = Request::post(format!("{}/2/file_transfers/{route}", self.web), body.to_string())
            .header("Content-Type", "application/json")
            .header("Cookie", &format!("t={tok}"))
            .header("X-CSRF-Token", &tok);
        match ctx.api_json(req).await {
            Err(Error::Http { code: 400 | 401 | 403 | 404 | 409 | 410, text }) => {
                tracing::debug!("Dropbox Transfer {route}: {text}");
                let t = text.to_lowercase();
                Err(Error::LinkNotFound(if t.contains("password") {
                    "Передача Dropbox защищена паролем — такие ссылки пока не поддерживаются.".into()
                } else {
                    transfer_gone()
                }))
            }
            other => other,
        }
    }

    async fn list_transfer(&self, ctx: &Ctx, link: &LinkRef) -> Result<Tree> {
        let id = self.transfer_id(ctx, link).await?;
        let r = self.transfer_rpc(ctx, "files/list_logged_out", json!({"transfer_id": id})).await?;
        let mut items: Vec<RemoteNode> = Vec::new();
        let mut zips: Vec<(String, Option<u64>)> = Vec::new();
        for f in r.get("files").and_then(Value::as_array).cloned().unwrap_or_default() {
            let Some(fid) = str_of(&f, "transfer_file_id") else { continue };
            let rel = str_of(&f, "relative_path").unwrap_or("_");
            let mut parts: Vec<&str> = rel.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
            let name = parts.pop().unwrap_or("_").to_string();
            let size = u64_of(&f, "file_size");
            let node = if f.get("obsolete_is_dir").and_then(Value::as_bool) == Some(true) {
                zips.push((name.clone(), size));
                let mut z = RemoteNode::file(format!("{name}.zip"), format!("{TRANSFER_ZIP}{id}:{fid}"), None);
                z.unpack = true;
                z
            } else {
                RemoteNode::file(name, format!("{TRANSFER}{id}:{fid}"), size)
            };
            put_node(&mut items, &parts, node);
        }
        if items.is_empty() {
            return Err(Error::LinkNotFound(transfer_gone()));
        }
        let note = transfer_note(&zips);
        if items.len() == 1 && !items[0].is_dir {
            let it = &items[0];
            let name = if it.unpack { it.name.trim_end_matches(".zip").to_string() } else { it.name.clone() };
            return Ok(Tree { name, single_file: true, items, note });
        }
        Ok(Tree { name: "Dropbox Transfer".into(), single_file: false, items, note })
    }

    async fn resolve_transfer(&self, ctx: &Ctx, remote: &str) -> Result<DirectUrl> {
        let (zip, rest) = match remote.strip_prefix(TRANSFER_ZIP) {
            Some(r) => (true, r),
            None => (false, remote.strip_prefix(TRANSFER).unwrap_or(remote)),
        };
        let (id, fid) = rest.split_once(':').ok_or_else(|| Error::LinkNotFound(transfer_gone()))?;
        let r = self
            .transfer_rpc(
                ctx,
                "files/download_logged_out",
                json!({"transfer_id": id, "requested_files_by_id": [fid], "is_preview_download": false}),
            )
            .await?;
        let url = str_of(&r, "url").unwrap_or("").trim_end_matches('#').to_string();
        if url.is_empty() {
            return Err(Error::Other("Dropbox Transfer не дал ссылку на скачивание.".into()));
        }
        let mut d = DirectUrl::get(url);
        d.no_resume = zip;
        Ok(d)
    }
}

fn transfer_gone() -> String {
    "Передача Dropbox не открылась: ссылка неправильная, передача удалена или срок её хранения истёк.".into()
}

/// `("transfer", id)` или `("t", код)` из ссылки Dropbox Transfer.
fn transfer_parts(url: &str) -> Option<(&'static str, String)> {
    let u = Url::parse(url).ok()?;
    let segs: Vec<&str> = u.path_segments()?.filter(|s| !s.is_empty()).collect();
    match segs.as_slice() {
        ["transfer", id, ..] => Some(("transfer", id.to_string())),
        ["t", code, ..] => Some(("t", code.to_string())),
        _ => None,
    }
}

/// Метка против подделки запросов: любая, лишь бы совпадала в куке и заголовке.
fn csrf_token() -> String {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{:x}{:x}", n, std::process::id())
}

/// Кладёт узел в дерево по пути папок, создавая недостающие.
fn put_node(items: &mut Vec<RemoteNode>, dirs: &[&str], node: RemoteNode) {
    let Some((first, rest)) = dirs.split_first() else {
        items.push(node);
        return;
    };
    let i = match items.iter().position(|n| n.is_dir && n.name == *first) {
        Some(i) => i,
        None => {
            items.push(RemoteNode::dir(*first, String::new(), Vec::new()));
            items.len() - 1
        }
    };
    put_node(&mut items[i].children, rest, node);
}

fn transfer_note(zips: &[(String, Option<u64>)]) -> Option<String> {
    let size = |s: &Option<u64>| s.map(|b| format!(" ({})", gydm_core::fmt::size(b))).unwrap_or_default();
    let what = match zips {
        [] => return None,
        [(name, s)] => format!("Папка «{name}»{} из Dropbox Transfer скачивается", size(s)),
        _ => "Папки из Dropbox Transfer скачиваются".to_string(),
    };
    Some(format!(
        "{what} одним ZIP-архивом: без выбора файлов внутри и без докачки — при обрыве связи архив начнётся заново. \
         Для распаковки на диске нужно ещё столько же места."
    ))
}

#[async_trait]
impl Provider for Dropbox {
    fn id(&self) -> ProviderId {
        ProviderId::Dropbox
    }

    /// `dropbox.com/scl/fi/…` (файл), `/scl/fo/…` (папка), старые `/s/…` и `/sh/…`,
    /// Dropbox Transfer — `/transfer/…` и короткие `/t/…`.
    fn parse(&self, url: &Url) -> Option<LinkRef> {
        let host = url.host_str()?.trim_start_matches("www.");
        if host != "dropbox.com" {
            return None;
        }
        let segs: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
        if let ["transfer" | "t", id, ..] = segs.as_slice() {
            return Some(LinkRef {
                provider: ProviderId::Dropbox,
                url: url.to_string(),
                key: format!("{WEB}/{}/{id}", segs[0]),
                base: String::new(),
                kind: LinkKind::Folder,
            });
        }
        let kind = match segs.as_slice() {
            ["scl", "fi", ..] | ["s", ..] => LinkKind::File,
            ["scl", "fo", ..] | ["sh", ..] => LinkKind::Folder,
            _ => return None,
        };
        // ссылка без лишних параметров, но с rlkey/st — они нужны для доступа
        let mut clean = url.clone();
        let keep: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| k == "rlkey" || k == "st")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        clean.set_query(None);
        if !keep.is_empty() {
            let mut q = clean.query_pairs_mut();
            for (k, v) in &keep {
                q.append_pair(k, v);
            }
        }
        clean.set_fragment(None);
        Some(LinkRef {
            provider: ProviderId::Dropbox,
            url: url.to_string(),
            key: clean.to_string(),
            base: String::new(),
            kind,
        })
    }

    async fn list(&self, ctx: &Ctx, link: &LinkRef) -> Result<Tree> {
        ctx.set_status("Открываю ссылку…");
        if transfer_parts(&link.key).is_some() {
            return self.list_transfer(ctx, link).await;
        }
        let name = link_name(&link.key);
        if let Some(token) = ctx.token(ProviderId::Dropbox).await {
            let meta = self.rpc(ctx, &token, "sharing/get_shared_link_metadata", json!({"url": link.key})).await?;
            let mname = str_of(&meta, "name").map(String::from).unwrap_or(name);
            if str_of(&meta, ".tag") == Some("folder") {
                let mut cnt = Counter::default();
                let items = self.fill(ctx, &token, &link.key, "", &mut cnt).await?;
                return Ok(Tree { name: mname, single_file: false, items, note: None });
            }
            return Ok(Tree {
                name: mname.clone(),
                single_file: true,
                items: vec![RemoteNode::file(mname, String::new(), u64_of(&meta, "size"))],
                note: None,
            });
        }
        if link.kind == LinkKind::Folder {
            let mut zip = RemoteNode::file(format!("{name}.zip"), ZIP, None);
            zip.unpack = true;
            return Ok(Tree { name, single_file: true, items: vec![zip], note: Some(zip_note()) });
        }
        let (fname, size) = self.probe(ctx, &link.key).await?;
        let fname = fname.unwrap_or(name);
        Ok(Tree {
            name: fname.clone(),
            single_file: true,
            items: vec![RemoteNode::file(fname, String::new(), size)],
            note: None,
        })
    }

    async fn resolve(&self, ctx: &Ctx, link: &LinkRef, file: &RemoteFile) -> Result<DirectUrl> {
        if file.remote.starts_with(TRANSFER) || file.remote.starts_with(TRANSFER_ZIP) {
            return self.resolve_transfer(ctx, &file.remote).await;
        }
        if file.remote == ZIP {
            let mut d = DirectUrl::get(direct_link(&link.key));
            d.no_resume = true;
            return Ok(d);
        }
        if !file.remote.is_empty() {
            let token = ctx.token(ProviderId::Dropbox).await.ok_or_else(|| {
                Error::NeedAccount("Для загрузки файлов из папки снова подключите Dropbox в настройках.".into())
            })?;
            let arg = header_json(&json!({"url": link.key, "path": file.remote}));
            return Ok(DirectUrl {
                url: format!("{}/sharing/get_shared_link_file", self.content),
                method: HttpMethod::Post,
                headers: vec![("Authorization".into(), format!("Bearer {token}")), ("Dropbox-API-Arg".into(), arg)],
                no_resume: false,
            });
        }
        Ok(DirectUrl::get(direct_link(&link.key)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Option<LinkRef> {
        Dropbox::default().parse(&gydm_core::provider::normalize_input(s).unwrap())
    }

    #[test]
    fn parses_links() {
        let l =
            p("https://www.dropbox.com/scl/fi/abc123/%D0%A4%D0%B8%D0%BB%D1%8C%D0%BC.mov?rlkey=k1&e=1&dl=0").unwrap();
        assert_eq!(l.kind, LinkKind::File);
        assert_eq!(l.key, "https://www.dropbox.com/scl/fi/abc123/%D0%A4%D0%B8%D0%BB%D1%8C%D0%BC.mov?rlkey=k1");
        assert_eq!(link_name(&l.key), "Фильм.mov");
        assert_eq!(
            direct_link(&l.key),
            "https://www.dropbox.com/scl/fi/abc123/%D0%A4%D0%B8%D0%BB%D1%8C%D0%BC.mov?rlkey=k1&dl=1"
        );
        assert_eq!(p("https://www.dropbox.com/scl/fo/xyz/AAA?rlkey=q&dl=0").unwrap().kind, LinkKind::Folder);
        assert_eq!(p("https://dropbox.com/sh/old/AAB").unwrap().kind, LinkKind::Folder);
        assert_eq!(p("https://www.dropbox.com/s/old/file.zip?dl=0").unwrap().kind, LinkKind::File);
        assert!(p("https://www.dropbox.com/home").is_none());
    }

    #[test]
    fn parses_transfer_links() {
        let l = p("https://www.dropbox.com/transfer/AAAAAPYTuC_4if?x=1").unwrap();
        assert_eq!(l.kind, LinkKind::Folder);
        assert_eq!(l.key, "https://www.dropbox.com/transfer/AAAAAPYTuC_4if");
        assert_eq!(transfer_parts(&l.key), Some(("transfer", "AAAAAPYTuC_4if".into())));
        let t = p("dropbox.com/t/6bqRDE9nzmGQamXl").unwrap();
        assert_eq!(t.key, "https://www.dropbox.com/t/6bqRDE9nzmGQamXl");
        assert_eq!(transfer_parts(&t.key), Some(("t", "6bqRDE9nzmGQamXl".into())));
        assert!(p("https://www.dropbox.com/transfer").is_none());
    }

    #[test]
    fn nested_transfer_paths() {
        let mut items = Vec::new();
        put_node(&mut items, &["a", "b"], RemoteNode::file("1.txt", "x", Some(1)));
        put_node(&mut items, &["a"], RemoteNode::file("2.txt", "y", Some(2)));
        put_node(&mut items, &[], RemoteNode::file("3.txt", "z", Some(3)));
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "a");
        assert_eq!(items[0].children.len(), 2);
        assert_eq!(items[0].children[0].children[0].name, "1.txt");
    }

    #[test]
    fn ascii_header() {
        assert_eq!(header_json(&json!({"path": "/Ф"})), "{\"path\":\"/\\u0424\"}");
    }
}

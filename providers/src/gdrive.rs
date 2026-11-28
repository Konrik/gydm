//! Google Drive.
//!
//! Без аккаунта: папка — разбор страницы `embeddedfolderview`, размер и имя файла —
//! запрос первого байта (`Range: bytes=0-0`) к `drive.usercontent.google.com/download`;
//! для больших файлов разбираем страницу-предупреждение. С аккаунтом — Drive API v3.
//! Google-документы (Docs, Sheets, Slides) в первой версии пропускаем.

use async_trait::async_trait;
use gydm_core::provider::{Ctx, Provider, Request};
use gydm_core::{DirectUrl, Error, LinkKind, LinkRef, ProviderId, RemoteFile, RemoteNode, Result, Tree};
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE};
use scraper::{Html, Selector};
use serde_json::Value;
use url::Url;

use crate::util::{Counter, esc, str_of, u64_of, unescape};

const DRIVE: &str = "https://drive.google.com";
const CONTENT: &str = "https://drive.usercontent.google.com";
const API: &str = "https://www.googleapis.com/drive/v3";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
pub const DOC_SKIP: &str = "Google-документ — в этой версии не скачивается";

pub struct GDrive {
    drive: String,
    content: String,
    api: String,
}

impl Default for GDrive {
    fn default() -> Self {
        GDrive { drive: DRIVE.into(), content: CONTENT.into(), api: API.into() }
    }
}

/// Что вернул запрос первого байта.
struct Probe {
    /// Итоговый адрес (после страницы-предупреждения).
    url: String,
    size: Option<u64>,
    name: Option<String>,
}

impl GDrive {
    pub fn with_hosts(drive: &str, content: &str, api: &str) -> Self {
        GDrive { drive: drive.into(), content: content.into(), api: api.into() }
    }

    fn download_url(&self, id: &str) -> String {
        format!("{}/download?id={}&export=download&confirm=t", self.content, esc(id))
    }

    /// Узнать размер и имя файла и обойти страницу «Не удалось проверить на вирусы».
    async fn probe(&self, ctx: &Ctx, id: &str) -> Result<Probe> {
        let mut url = self.download_url(id);
        for _ in 0..3 {
            let resp = ctx.guard(async { Ok(ctx.http.get(&url).header(RANGE, "bytes=0-0").send().await?) }).await?;
            let code = resp.status().as_u16();
            if code == 404 {
                return Err(Error::LinkNotFound("Файл не найден: ссылка удалена или неправильная.".into()));
            }
            if code == 401 || code == 403 {
                return Err(Error::LinkNotFound(
                    "Файл закрыт. Нужен доступ «Все, у кого есть ссылка» или вход в аккаунт Google.".into(),
                ));
            }
            if code == 429 {
                return Err(Error::Limit(limit_text()));
            }
            if code >= 400 {
                return Err(Error::Http { code, text: String::new() });
            }
            let h = resp.headers();
            let ctype = h.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
            let name = h.get(CONTENT_DISPOSITION).and_then(|v| v.to_str().ok()).and_then(disposition_name);
            let range_total = h
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit('/').next())
                .and_then(|t| t.trim().parse::<u64>().ok());
            let len = h.get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
            if ctype.starts_with("text/html") && name.is_none() {
                let page = ctx.guard(async { Ok(resp.text().await?) }).await?;
                if is_quota_page(&page) {
                    return Err(Error::Limit(limit_text()));
                }
                match confirm_url(&page) {
                    Some(next) if next != url => {
                        url = next;
                        continue;
                    }
                    _ => {
                        return Err(Error::Mismatch(
                            "Google отдал страницу вместо файла. Возможно, файл закрыт или это Google-документ.".into(),
                        ));
                    }
                }
            }
            let size = if code == 206 { range_total } else { len };
            return Ok(Probe { url, size, name });
        }
        Err(Error::Mismatch("Google не отдал файл после страницы-предупреждения".into()))
    }

    // ---------- без аккаунта ----------

    async fn folder_page(&self, ctx: &Ctx, id: &str) -> Result<(String, Vec<Entry>)> {
        let url = format!("{}/embeddedfolderview?id={}", self.drive, esc(id));
        let html = match ctx.api_text(Request::get(url).header("Accept", "text/html")).await {
            Ok(t) => t,
            Err(Error::Http { code: 400 | 403 | 404, .. }) => {
                return Err(Error::LinkNotFound(
                    "Папка не открылась: она удалена или закрыта (нужен доступ «Все, у кого есть ссылка»).".into(),
                ));
            }
            Err(e) => return Err(e),
        };
        Ok(parse_folder_page(&html))
    }

    fn fill_public<'a>(
        &'a self,
        ctx: &'a Ctx,
        id: &'a str,
        entries: Vec<Entry>,
        cnt: &'a mut Counter,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<Vec<RemoteNode>>> + Send + 'a>> {
        Box::pin(async move {
            let _ = id;
            let mut out = Vec::new();
            for e in entries {
                ctx.check_cancel()?;
                match e.kind {
                    EntryKind::Folder => {
                        cnt.dirs += 1;
                        ctx.set_status(cnt.text());
                        let (_, kids) = self.folder_page(ctx, &e.id).await?;
                        let kids = self.fill_public(ctx, &e.id, kids, cnt).await?;
                        out.push(RemoteNode::dir(e.name, e.id, kids));
                    }
                    EntryKind::Doc => {
                        let mut n = RemoteNode::file(e.name, e.id, None);
                        n.skip_reason = Some(DOC_SKIP.into());
                        out.push(n);
                    }
                    EntryKind::File => {
                        cnt.files += 1;
                        ctx.set_status(format!("{} · узнаю размеры", cnt.text()));
                        let size = match self.probe(ctx, &e.id).await {
                            Ok(p) => p.size,
                            Err(Error::Cancelled) => return Err(Error::Cancelled),
                            Err(err) => {
                                tracing::warn!("размер {} не узнал: {err}", e.name);
                                None
                            }
                        };
                        out.push(RemoteNode::file(e.name, e.id, size));
                    }
                }
            }
            Ok(out)
        })
    }

    // ---------- с аккаунтом ----------

    async fn api_get(&self, ctx: &Ctx, token: &str, url: String) -> Result<Value> {
        ctx.api_json(Request::get(url).header("Authorization", &format!("Bearer {token}"))).await
    }

    async fn meta(&self, ctx: &Ctx, token: &str, id: &str) -> Result<Value> {
        let url = format!(
            "{}/files/{}?fields=id,name,mimeType,size,md5Checksum,sha256Checksum&supportsAllDrives=true",
            self.api,
            esc(id)
        );
        match self.api_get(ctx, token, url).await {
            Err(Error::Http { code: 404, .. }) => {
                Err(Error::LinkNotFound("Не найдено: ссылка удалена или у аккаунта нет доступа.".into()))
            }
            other => other,
        }
    }

    fn fill_api<'a>(
        &'a self,
        ctx: &'a Ctx,
        token: &'a str,
        id: &'a str,
        cnt: &'a mut Counter,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<Vec<RemoteNode>>> + Send + 'a>> {
        Box::pin(async move {
            let mut out = Vec::new();
            let mut page_token: Option<String> = None;
            loop {
                let q = esc(&format!("'{id}' in parents and trashed = false"));
                let mut url = format!(
                    "{}/files?q={q}&pageSize=1000&supportsAllDrives=true&includeItemsFromAllDrives=true\
                     &fields=nextPageToken,files(id,name,mimeType,size,md5Checksum,sha256Checksum)",
                    self.api
                );
                if let Some(t) = &page_token {
                    url.push_str("&pageToken=");
                    url.push_str(&esc(t));
                }
                let r = self.api_get(ctx, token, url).await?;
                for f in r.get("files").and_then(Value::as_array).cloned().unwrap_or_default() {
                    ctx.check_cancel()?;
                    let fid = str_of(&f, "id").unwrap_or("").to_string();
                    let name = str_of(&f, "name").unwrap_or("_").to_string();
                    let mime = str_of(&f, "mimeType").unwrap_or("");
                    if mime == FOLDER_MIME {
                        cnt.dirs += 1;
                        ctx.set_status(cnt.text());
                        let kids = self.fill_api(ctx, token, &fid, cnt).await?;
                        out.push(RemoteNode::dir(name, fid, kids));
                    } else {
                        cnt.files += 1;
                        out.push(api_file(&f, name, fid));
                    }
                }
                page_token = str_of(&r, "nextPageToken").map(String::from);
                if page_token.is_none() {
                    break;
                }
            }
            Ok(out)
        })
    }
}

fn api_file(f: &Value, name: String, id: String) -> RemoteNode {
    let mime = str_of(f, "mimeType").unwrap_or("");
    let mut n = RemoteNode::file(name, id, u64_of(f, "size"));
    n.md5 = str_of(f, "md5Checksum").map(String::from);
    n.sha256 = str_of(f, "sha256Checksum").map(String::from);
    if mime.starts_with("application/vnd.google-apps.") {
        n.skip_reason = Some(DOC_SKIP.into());
    }
    n
}

pub fn limit_text() -> String {
    "Google: слишком много скачиваний этого файла за сутки. Повторю позже; чтобы обойти лимит, подключи аккаунт Google."
        .into()
}

fn is_quota_page(html: &str) -> bool {
    let low = html.to_lowercase();
    low.contains("quota exceeded")
        || low.contains("too many users have viewed or downloaded")
        || low.contains("превышен лимит")
        || low.contains("слишком много пользователей")
}

/// Адрес из формы на странице «Не удалось проверить файл на вирусы».
pub fn confirm_url(html: &str) -> Option<String> {
    let doc = Html::parse_document(html);
    let form_sel = Selector::parse("form#download-form, form[action*='download']").ok()?;
    let input_sel = Selector::parse("input[type='hidden'], input[name]").ok()?;
    let form = doc.select(&form_sel).next()?;
    let action = form.value().attr("action")?.to_string();
    let mut url = Url::parse(&action).ok()?;
    {
        let mut q = url.query_pairs_mut();
        for i in form.select(&input_sel) {
            if let (Some(n), Some(v)) = (i.value().attr("name"), i.value().attr("value")) {
                q.append_pair(n, v);
            }
        }
    }
    Some(url.to_string())
}

/// Имя файла из `Content-Disposition` (`filename*=UTF-8''…` или `filename="…"`).
pub fn disposition_name(v: &str) -> Option<String> {
    for part in v.split(';').map(str::trim) {
        if let Some(rest) = part.strip_prefix("filename*=") {
            let rest = rest.trim_matches('"');
            let enc = rest.split_once("''").map(|(_, s)| s).unwrap_or(rest);
            return Some(unescape(enc));
        }
    }
    for part in v.split(';').map(str::trim) {
        if let Some(rest) = part.strip_prefix("filename=") {
            let raw = rest.trim_matches('"');
            // сервер мог прислать UTF-8 байтами в latin1-заголовке
            return Some(raw.to_string());
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Folder,
    Doc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub name: String,
    pub kind: EntryKind,
}

/// Страница `embeddedfolderview`: заголовок — имя папки, `div.flip-entry` — элементы.
pub fn parse_folder_page(html: &str) -> (String, Vec<Entry>) {
    let doc = Html::parse_document(html);
    let title = Selector::parse("title").ok().and_then(|s| doc.select(&s).next()).map(|t| t.text().collect::<String>());
    let entry_sel = Selector::parse("div.flip-entry").unwrap();
    let title_sel = Selector::parse("div.flip-entry-title").unwrap();
    let a_sel = Selector::parse("a").unwrap();
    let mut out = Vec::new();
    for e in doc.select(&entry_sel) {
        let id = e.value().attr("id").and_then(|s| s.strip_prefix("entry-")).unwrap_or("").to_string();
        let name = e.select(&title_sel).next().map(|t| t.text().collect::<String>()).unwrap_or_default();
        let href = e.select(&a_sel).next().and_then(|a| a.value().attr("href")).unwrap_or("");
        if id.is_empty() || name.trim().is_empty() {
            continue;
        }
        let kind = if href.contains("/folders/") {
            EntryKind::Folder
        } else if href.contains("docs.google.com") && !href.contains("/file/") {
            EntryKind::Doc
        } else {
            EntryKind::File
        };
        out.push(Entry { id, name: name.trim().to_string(), kind });
    }
    let name = title.map(|t| t.trim().trim_end_matches("- Google Drive").trim().to_string()).unwrap_or_default();
    (name, out)
}

#[async_trait]
impl Provider for GDrive {
    fn id(&self) -> ProviderId {
        ProviderId::GDrive
    }

    /// `drive.google.com/file/d/…`, `/drive/folders/…`, `open?id=…`, `uc?id=…`.
    fn parse(&self, url: &Url) -> Option<LinkRef> {
        let host = url.host_str()?;
        if !matches!(host, "drive.google.com" | "docs.google.com" | "drive.usercontent.google.com") {
            return None;
        }
        let segs: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
        let q = |k: &str| url.query_pairs().find(|(n, _)| n == k).map(|(_, v)| v.to_string());
        let mut doc = false;
        let (id, kind) = if let Some(i) = segs.iter().position(|s| *s == "folders") {
            (segs.get(i + 1)?.to_string(), LinkKind::Folder)
        } else if let Some(i) = segs.iter().position(|s| *s == "d") {
            doc = host == "docs.google.com" && segs.first() != Some(&"file");
            (segs.get(i + 1)?.to_string(), LinkKind::File)
        } else if segs.contains(&"folderview") {
            (q("id")?, LinkKind::Folder)
        } else {
            (q("id")?, LinkKind::File)
        };
        if id.is_empty() {
            return None;
        }
        Some(LinkRef {
            provider: ProviderId::GDrive,
            url: url.to_string(),
            key: id,
            base: if doc { "doc".into() } else { String::new() },
            kind,
        })
    }

    async fn list(&self, ctx: &Ctx, link: &LinkRef) -> Result<Tree> {
        if link.base == "doc" {
            return Err(Error::Other(
                "Это Google-документ (Docs, Таблицы или Презентации). Их экспорт появится в следующих версиях.".into(),
            ));
        }
        ctx.set_status("Открываю ссылку…");
        let mut cnt = Counter::default();
        if let Some(token) = ctx.token(ProviderId::GDrive).await {
            let m = self.meta(ctx, &token, &link.key).await?;
            let name = str_of(&m, "name").unwrap_or("Google Drive").to_string();
            if str_of(&m, "mimeType") == Some(FOLDER_MIME) {
                let items = self.fill_api(ctx, &token, &link.key, &mut cnt).await?;
                return Ok(Tree { name, single_file: false, items, note: None });
            }
            return Ok(Tree {
                name: name.clone(),
                single_file: true,
                items: vec![api_file(&m, name, link.key.clone())],
                note: None,
            });
        }
        if link.kind == LinkKind::Folder {
            let (name, entries) = self.folder_page(ctx, &link.key).await?;
            let items = self.fill_public(ctx, &link.key, entries, &mut cnt).await?;
            let note = (items.is_empty()).then(|| {
                "Google не показал содержимое папки без входа. Подключи аккаунт Google — тогда будет полное дерево."
                    .to_string()
            });
            let name = if name.is_empty() { "Google Drive".to_string() } else { name };
            return Ok(Tree { name, single_file: false, items, note });
        }
        let p = self.probe(ctx, &link.key).await?;
        let name = p.name.unwrap_or_else(|| link.key.clone());
        Ok(Tree {
            name: name.clone(),
            single_file: true,
            items: vec![RemoteNode::file(name, link.key.clone(), p.size)],
            note: None,
        })
    }

    async fn resolve(&self, ctx: &Ctx, _link: &LinkRef, file: &RemoteFile) -> Result<DirectUrl> {
        if let Some(token) = ctx.token(ProviderId::GDrive).await {
            let url = format!("{}/files/{}?alt=media&supportsAllDrives=true", self.api, esc(&file.remote));
            return Ok(DirectUrl::get(url).header("Authorization", format!("Bearer {token}")));
        }
        let p = self.probe(ctx, &file.remote).await?;
        Ok(DirectUrl::get(p.url))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Option<LinkRef> {
        GDrive::default().parse(&gydm_core::provider::normalize_input(s).unwrap())
    }

    #[test]
    fn parses_links() {
        let l = p("https://drive.google.com/file/d/1AbC_d-9/view?usp=sharing").unwrap();
        assert_eq!((l.key.as_str(), l.kind), ("1AbC_d-9", LinkKind::File));
        let l = p("https://drive.google.com/drive/folders/0Bxyz?usp=drive_link").unwrap();
        assert_eq!((l.key.as_str(), l.kind), ("0Bxyz", LinkKind::Folder));
        let l = p("https://drive.google.com/drive/u/1/folders/QQ").unwrap();
        assert_eq!(l.key, "QQ");
        assert_eq!(p("https://drive.google.com/open?id=ZZ").unwrap().key, "ZZ");
        assert_eq!(p("https://drive.google.com/uc?export=download&id=YY").unwrap().key, "YY");
        assert_eq!(p("https://docs.google.com/document/d/DOC/edit").unwrap().base, "doc");
        assert!(p("https://drive.google.com/").is_none());
    }

    #[test]
    fn parses_folder_page() {
        let html = r#"<html><head><title>Съёмка - Google Drive</title></head><body>
          <div class="flip-entry" id="entry-F1"><a href="https://drive.google.com/file/d/F1/view?usp=drive_web">
            <div class="flip-entry-info"><div class="flip-entry-title">1124.mov</div></div></a></div>
          <div class="flip-entry" id="entry-D1"><a href="https://drive.google.com/drive/folders/D1">
            <div class="flip-entry-title">день 2</div></a></div>
          <div class="flip-entry" id="entry-G1"><a href="https://docs.google.com/document/d/G1/edit">
            <div class="flip-entry-title">Сценарий</div></a></div>
        </body></html>"#;
        let (name, e) = parse_folder_page(html);
        assert_eq!(name, "Съёмка");
        assert_eq!(e.len(), 3);
        assert_eq!(e[0], Entry { id: "F1".into(), name: "1124.mov".into(), kind: EntryKind::File });
        assert_eq!(e[1].kind, EntryKind::Folder);
        assert_eq!(e[2].kind, EntryKind::Doc);
    }

    #[test]
    fn parses_warning_page() {
        let html = r#"<html><body><form id="download-form" action="https://drive.usercontent.google.com/download" method="get">
          <input type="submit" value="Download anyway"/>
          <input type="hidden" name="id" value="ABC"><input type="hidden" name="export" value="download">
          <input type="hidden" name="confirm" value="t"><input type="hidden" name="uuid" value="u-1"></form></body></html>"#;
        assert_eq!(
            confirm_url(html).unwrap(),
            "https://drive.usercontent.google.com/download?id=ABC&export=download&confirm=t&uuid=u-1"
        );
    }

    #[test]
    fn disposition() {
        assert_eq!(
            disposition_name("attachment; filename=\"x.mov\"; filename*=UTF-8''%D0%A4%D0%B8%D0%BB%D1%8C%D0%BC.mov")
                .unwrap(),
            "Фильм.mov"
        );
        assert_eq!(disposition_name("attachment; filename=\"a b.zip\"").unwrap(), "a b.zip");
        assert!(is_quota_page("<p>Too many users have viewed or downloaded this file recently.</p>"));
    }
}

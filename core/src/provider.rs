//! Сервис отдаёт дерево файлов и прямые ссылки; сами байты качает общий движок.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::{Error, Result};
use crate::model::{DirectUrl, LinkRef, ProviderId, RemoteFile, Tree};

#[async_trait]
pub trait Provider: Send + Sync {
    fn id(&self) -> ProviderId;
    /// Своя ли ссылка.
    fn parse(&self, url: &Url) -> Option<LinkRef>;
    /// Дерево: папки, файлы, размеры.
    async fn list(&self, ctx: &Ctx, link: &LinkRef) -> Result<Tree>;
    /// Свежая прямая ссылка + заголовки. Запрашивается заново перед каждой попыткой.
    async fn resolve(&self, ctx: &Ctx, link: &LinkRef, file: &RemoteFile) -> Result<DirectUrl>;
}

/// Токен доступа к аккаунту сервиса (Google, Dropbox), если пользователь вошёл.
#[async_trait]
pub trait AuthSource: Send + Sync {
    async fn access_token(&self, provider: ProviderId) -> Option<String>;

    /// У задания всегда есть конкретный владелец, даже после смены активного Диска.
    async fn yandex_token(&self, _uid: &str) -> Option<String> {
        None
    }
}

pub type StatusFn = Arc<dyn Fn(String) + Send + Sync>;

/// Всё, что нужно сервису для запросов.
#[derive(Clone)]
pub struct Ctx {
    pub http: reqwest::Client,
    pub cancel: CancellationToken,
    /// Строка состояния: «Читаю список… папок: 3, файлов: 40», «Нет связи…».
    pub status: StatusFn,
    /// Пауза между повторами (10 с, в тестах меньше).
    pub retry_delay: Duration,
    /// Таймаут на ответ и на каждое чтение (60 с).
    pub timeout: Duration,
    pub auth: Option<Arc<dyn AuthSource>>,
    /// Сервис, от чьего имени пишем «Нет связи с …».
    pub provider: Option<ProviderId>,
}

impl Ctx {
    pub fn new(http: reqwest::Client) -> Self {
        Ctx {
            http,
            cancel: CancellationToken::new(),
            status: Arc::new(|_| {}),
            retry_delay: Duration::from_secs(10),
            timeout: Duration::from_secs(60),
            auth: None,
            provider: None,
        }
    }

    pub fn set_status(&self, text: impl Into<String>) {
        (self.status)(text.into());
    }

    pub fn check_cancel(&self) -> Result<()> {
        if self.cancel.is_cancelled() { Err(Error::Cancelled) } else { Ok(()) }
    }

    /// Ждёт, но просыпается по «Стоп».
    pub async fn sleep(&self, d: Duration) -> Result<()> {
        tokio::select! {
            _ = self.cancel.cancelled() => Err(Error::Cancelled),
            _ = tokio::time::sleep(d) => Ok(()),
        }
    }

    /// Любая сетевая операция с таймаутом и «Стоп».
    pub async fn guard<T>(&self, fut: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            _ = self.cancel.cancelled() => Err(Error::Cancelled),
            r = tokio::time::timeout(self.timeout, fut) => match r {
                Ok(v) => v,
                Err(_) => Err(Error::Net(format!("сервер не отвечает {} с", self.timeout.as_secs()))),
            },
        }
    }

    pub async fn token(&self, p: ProviderId) -> Option<String> {
        match &self.auth {
            Some(a) => a.access_token(p).await,
            None => None,
        }
    }

    fn with_name(&self) -> &'static str {
        self.provider.map(|p| p.with_name()).unwrap_or("сервисом")
    }

    /// Один запрос к API без повторов: код ≥ 400 — ошибка `Http`.
    pub async fn request_text(&self, req: Request) -> Result<(u16, String)> {
        let mut rb = match req.method {
            crate::model::HttpMethod::Get => self.http.get(&req.url),
            crate::model::HttpMethod::Post => self.http.post(&req.url),
        };
        rb = rb.headers(req.headers.clone());
        if let Some(body) = &req.body {
            rb = rb.body(body.clone());
        }
        let resp = self.guard(async { Ok(rb.send().await?) }).await?;
        let code = resp.status().as_u16();
        let text = self.guard(async { Ok(resp.text().await?) }).await?;
        if code >= 400 {
            return Err(Error::Http { code, text: short(&text) });
        }
        Ok((code, text))
    }

    /// Запрос к API сервиса. Пока нет связи или сервер просит подождать (5xx, 429) —
    /// ждёт и повторяет до «Стоп». Ошибки 4xx возвращает сразу.
    pub async fn api_text(&self, req: Request) -> Result<String> {
        loop {
            match self.request_text(req.clone()).await {
                Ok((_, t)) => return Ok(t),
                Err(Error::Http { code, text }) if (400..500).contains(&code) && code != 429 => {
                    return Err(Error::Http { code, text });
                }
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(e @ (Error::Net(_) | Error::Http { .. })) => {
                    if e.http_code() == Some(429) {
                        self.set_status(format!(
                            "{} просит не торопиться (слишком много запросов). Повтор через {} с…",
                            self.provider.map(|p| p.title()).unwrap_or("Сервис"),
                            self.retry_delay.as_secs()
                        ));
                    } else {
                        self.set_status(format!(
                            "Нет связи с {} ({}). Повтор через {} с…",
                            self.with_name(),
                            e,
                            self.retry_delay.as_secs()
                        ));
                    }
                    self.sleep(self.retry_delay).await?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub async fn api_json(&self, req: Request) -> Result<serde_json::Value> {
        let t = self.api_text(req).await?;
        Ok(serde_json::from_str(&t)?)
    }

    pub async fn get_json(&self, url: &str) -> Result<serde_json::Value> {
        self.api_json(Request::get(url)).await
    }
}

/// Описание запроса — его можно повторить.
#[derive(Clone, Debug)]
pub struct Request {
    pub method: crate::model::HttpMethod,
    pub url: String,
    pub headers: HeaderMap,
    pub body: Option<String>,
}

impl Request {
    pub fn get(url: impl Into<String>) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(reqwest::header::ACCEPT, HeaderValue::from_static("application/json"));
        Request { method: crate::model::HttpMethod::Get, url: url.into(), headers, body: None }
    }

    pub fn post(url: impl Into<String>, body: impl Into<String>) -> Self {
        let mut r = Request::get(url);
        r.method = crate::model::HttpMethod::Post;
        r.body = Some(body.into());
        r
    }

    pub fn header(mut self, k: &str, v: &str) -> Self {
        if let (Ok(k), Ok(v)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
            self.headers.insert(k, v);
        }
        self
    }
}

fn short(text: &str) -> String {
    let t: String = text.chars().take(300).collect();
    t.trim().to_string()
}

/// Ссылка, как её вставили: без пробелов и кавычек, со схемой.
pub fn normalize_input(link: &str) -> Option<Url> {
    let t = link.trim().trim_matches(['"', '\'', '<', '>']).trim();
    if t.is_empty() {
        return None;
    }
    let with_scheme =
        if t.starts_with("http://") || t.starts_with("https://") { t.to_string() } else { format!("https://{t}") };
    Url::parse(&with_scheme).ok().filter(|u| u.host_str().is_some_and(|h| h.contains('.')))
}

/// Найти сервис, который понимает ссылку.
pub fn detect(providers: &[Arc<dyn Provider>], link: &str) -> Option<LinkRef> {
    let url = normalize_input(link)?;
    providers.iter().find_map(|p| p.parse(&url))
}

/// Вытащить из текста все ссылки (по одной на строку или через пробел).
pub fn split_links(text: &str) -> Vec<String> {
    text.split(|c: char| c.is_whitespace())
        .map(|s| s.trim().trim_matches(['"', '\'', ',', ';']))
        .filter(|s| s.contains('.') && s.contains('/'))
        .map(String::from)
        .collect()
}

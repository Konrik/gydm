//! Аккаунты Google и Dropbox: вход через браузер (OAuth с PKCE и редиректом на localhost),
//! токены — в диспетчере учётных данных Windows (keyring), не открытым текстом.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use gydm_core::ProviderId;
use gydm_core::provider::AuthSource;
use gydm_core::settings::Settings;
use oauth2::basic::BasicClient;
use oauth2::{
    AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, PkceCodeChallenge, RedirectUrl, RefreshToken, Scope,
    TokenResponse, TokenUrl,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const KEYRING_SERVICE: &str = "gydm";
/// Порт для Dropbox: адрес редиректа нужно заранее вписать в настройки приложения Dropbox.
pub const DROPBOX_PORT: u16 = 47863;

/// Адрес возврата после входа в Dropbox. Его нужно точно так же вписать
/// в «Redirect URIs» своего приложения в Dropbox App Console.
pub fn dropbox_redirect() -> String {
    format!("http://localhost:{DROPBOX_PORT}/")
}

#[derive(Clone, Serialize, Deserialize)]
struct Stored {
    refresh: Option<String>,
    access: String,
    /// Когда истекает доступ, секунды Unix.
    expires_at: Option<i64>,
}

struct Live {
    access: String,
    refresh: Option<String>,
    expires: Option<Instant>,
}

#[derive(Clone, Default)]
pub struct Keys {
    pub google_id: String,
    pub google_secret: String,
    pub dropbox_key: String,
}

impl Keys {
    /// Ключи из настроек, а если там пусто — встроенные при сборке.
    pub fn from_settings(s: &Settings) -> Keys {
        let pick = |v: &str, built: Option<&str>| {
            if v.trim().is_empty() { built.unwrap_or("").to_string() } else { v.trim().to_string() }
        };
        Keys {
            google_id: pick(&s.google_client_id, option_env!("GYDM_GOOGLE_CLIENT_ID")),
            google_secret: pick(&s.google_client_secret, option_env!("GYDM_GOOGLE_CLIENT_SECRET")),
            dropbox_key: pick(&s.dropbox_app_key, option_env!("GYDM_DROPBOX_APP_KEY")),
        }
    }
}

pub struct Accounts {
    http: reqwest::Client,
    keys: Mutex<Keys>,
    live: HashMap<ProviderId, tokio::sync::Mutex<Option<Live>>>,
    connected: Mutex<HashMap<ProviderId, bool>>,
}

fn user(p: ProviderId) -> &'static str {
    match p {
        ProviderId::GDrive => "google",
        ProviderId::Dropbox => "dropbox",
        _ => "other",
    }
}

fn entry(p: ProviderId) -> Option<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, user(p)).ok()
}

fn load(p: ProviderId) -> Option<Stored> {
    let s = entry(p)?.get_password().ok()?;
    serde_json::from_str(&s).ok()
}

/// В запись диспетчера учётных данных Windows влезает 2560 байт — 1280 знаков UTF-16.
/// Токен доступа Dropbox бывает длиннее, поэтому с запасом.
const SECRET_MAX: usize = 1200;

/// Что кладём в диспетчер: всё, если влезает, иначе только токен продления —
/// по нему при следующем запуске выдадут свежий токен доступа.
fn to_store(s: &Stored) -> String {
    let full = serde_json::to_string(s).unwrap_or_default();
    if full.encode_utf16().count() <= SECRET_MAX || s.refresh.is_none() {
        return full;
    }
    serde_json::to_string(&Stored { access: String::new(), refresh: s.refresh.clone(), expires_at: None })
        .unwrap_or_default()
}

fn save(p: ProviderId, s: &Stored) -> Result<(), String> {
    let e = entry(p).ok_or_else(|| "диспетчер учётных данных Windows недоступен".to_string())?;
    e.set_password(&to_store(s)).map_err(|err| {
        tracing::warn!("токен не сохранился в диспетчере учётных данных: {err}");
        err.to_string()
    })
}

struct Endpoints {
    auth: &'static str,
    token: &'static str,
    scopes: &'static [&'static str],
}

fn endpoints(p: ProviderId) -> Endpoints {
    match p {
        ProviderId::GDrive => Endpoints {
            auth: "https://accounts.google.com/o/oauth2/v2/auth",
            token: "https://oauth2.googleapis.com/token",
            scopes: &["https://www.googleapis.com/auth/drive.readonly"],
        },
        _ => Endpoints {
            auth: "https://www.dropbox.com/oauth2/authorize",
            token: "https://api.dropboxapi.com/oauth2/token",
            scopes: &["files.metadata.read", "files.content.read", "sharing.read"],
        },
    }
}

impl Accounts {
    pub fn new(http: reqwest::Client, keys: Keys) -> Self {
        let mut connected = HashMap::new();
        for p in [ProviderId::GDrive, ProviderId::Dropbox] {
            connected.insert(p, load(p).is_some());
        }
        Accounts {
            http,
            keys: Mutex::new(keys),
            live: connected.keys().map(|p| (*p, Default::default())).collect(),
            connected: Mutex::new(connected),
        }
    }

    pub fn set_keys(&self, k: Keys) {
        *self.keys.lock().unwrap() = k;
    }

    pub fn is_connected(&self, p: ProviderId) -> bool {
        self.connected.lock().unwrap().get(&p).copied().unwrap_or(false)
    }

    fn client_id(&self, p: ProviderId) -> (String, Option<String>) {
        let k = self.keys.lock().unwrap();
        match p {
            ProviderId::GDrive => (k.google_id.clone(), Some(k.google_secret.clone()).filter(|s| !s.is_empty())),
            _ => (k.dropbox_key.clone(), None),
        }
    }

    /// Вход через браузер. Возвращает понятный текст ошибки.
    pub async fn connect(&self, p: ProviderId) -> Result<(), String> {
        let (id, secret) = self.client_id(p);
        if id.is_empty() {
            return Err(format!(
                "Для входа в {} нужен ключ приложения. Впишите его в Настройках → Аккаунты.",
                p.title()
            ));
        }
        let listener = match p {
            ProviderId::Dropbox => TcpListener::bind(("127.0.0.1", DROPBOX_PORT)).await,
            _ => TcpListener::bind(("127.0.0.1", 0)).await,
        }
        .map_err(|e| format!("Не получилось открыть порт для входа: {e}"))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let redirect = match p {
            ProviderId::Dropbox => dropbox_redirect(),
            _ => format!("http://127.0.0.1:{port}/"),
        };
        let ep = endpoints(p);
        let mut client = BasicClient::new(ClientId::new(id))
            .set_auth_uri(AuthUrl::new(ep.auth.into()).map_err(|e| e.to_string())?)
            .set_token_uri(TokenUrl::new(ep.token.into()).map_err(|e| e.to_string())?)
            .set_redirect_uri(RedirectUrl::new(redirect).map_err(|e| e.to_string())?);
        if let Some(s) = secret.clone() {
            client = client.set_client_secret(ClientSecret::new(s));
        }
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let mut req = client.authorize_url(CsrfToken::new_random).set_pkce_challenge(challenge);
        for s in ep.scopes {
            req = req.add_scope(Scope::new((*s).into()));
        }
        req = match p {
            ProviderId::GDrive => req.add_extra_param("access_type", "offline").add_extra_param("prompt", "consent"),
            _ => req.add_extra_param("token_access_type", "offline"),
        };
        let (url, csrf) = req.url();
        if !crate::platform::open_url(url.as_str()) {
            return Err("Не открылся браузер для входа.".into());
        }

        let (code, state) = tokio::time::timeout(Duration::from_secs(300), wait_redirect(&listener))
            .await
            .map_err(|_| "Вход не завершён за 5 минут.".to_string())??;
        if state != *csrf.secret() {
            return Err("Ответ браузера не совпал с запросом входа. Попробуйте ещё раз.".into());
        }
        let http = self.http.clone();
        let token = client
            .exchange_code(AuthorizationCode::new(code))
            .set_pkce_verifier(verifier)
            .request_async(&move |r| send(http.clone(), r))
            .await
            .map_err(|e| format!("Сервис не выдал доступ: {e}"))?;
        let stored = Stored {
            access: token.access_token().secret().clone(),
            refresh: token.refresh_token().map(|r| r.secret().clone()),
            expires_at: token.expires_in().map(|d| chrono::Utc::now().timestamp() + d.as_secs() as i64),
        };
        let mut slot = self.live.get(&p).ok_or("Сервис не поддерживается")?.lock().await;
        let saved = save(p, &stored);
        *slot = Some(Live {
            access: stored.access.clone(),
            refresh: stored.refresh.clone(),
            expires: token.expires_in().map(|d| Instant::now() + d),
        });
        self.connected.lock().unwrap().insert(p, true);
        saved.map_err(|e| {
            format!("Вход выполнен, но не сохранился ({e}). Сейчас аккаунт работает, после перезапуска программы войдите снова.")
        })
    }

    pub async fn disconnect(&self, p: ProviderId) {
        let Some(slot) = self.live.get(&p) else { return };
        let mut slot = slot.lock().await;
        if let Some(e) = entry(p) {
            let _ = e.delete_credential();
        }
        *slot = None;
        self.connected.lock().unwrap().insert(p, false);
    }

    async fn refresh(&self, p: ProviderId, refresh: &str) -> Option<Live> {
        let (id, secret) = self.client_id(p);
        if id.is_empty() {
            return None;
        }
        let ep = endpoints(p);
        let mut client = BasicClient::new(ClientId::new(id)).set_token_uri(TokenUrl::new(ep.token.into()).ok()?);
        if let Some(s) = secret {
            client = client.set_client_secret(ClientSecret::new(s));
        }
        let http = self.http.clone();
        let t = client
            .exchange_refresh_token(&RefreshToken::new(refresh.to_string()))
            .request_async(&move |r| send(http.clone(), r))
            .await
            .map_err(|e| tracing::warn!("токен {} не обновился: {e}", p.title()))
            .ok()?;
        let live = Live {
            access: t.access_token().secret().clone(),
            refresh: t.refresh_token().map(|r| r.secret().clone()).or_else(|| Some(refresh.to_string())),
            expires: t.expires_in().map(|d| Instant::now() + d),
        };
        let _ = save(
            p,
            &Stored {
                access: live.access.clone(),
                refresh: live.refresh.clone(),
                expires_at: t.expires_in().map(|d| chrono::Utc::now().timestamp() + d.as_secs() as i64),
            },
        );
        Some(live)
    }
}

#[async_trait]
impl AuthSource for Accounts {
    async fn access_token(&self, p: ProviderId) -> Option<String> {
        let mut live = self.live.get(&p)?.lock().await;
        if !self.is_connected(p) {
            return None;
        }
        if live.is_none() {
            let s = load(p)?;
            let expires = s.expires_at.map(|t| {
                let left = t - chrono::Utc::now().timestamp();
                Instant::now() + Duration::from_secs(left.max(0) as u64)
            });
            *live = Some(Live { access: s.access, refresh: s.refresh, expires });
        }
        let cur = live.as_ref()?;
        // пустой токен доступа — сохранён был только токен продления
        let stale = cur.access.is_empty() || cur.expires.is_some_and(|e| e <= Instant::now() + Duration::from_secs(60));
        if stale && let Some(r) = cur.refresh.clone() {
            let fresh = self.refresh(p, &r).await?;
            let token = fresh.access.clone();
            *live = Some(fresh);
            return Some(token);
        }
        if cur.access.is_empty() {
            return None;
        }
        Some(cur.access.clone())
    }
}

/// Ждём, когда браузер вернётся на localhost с кодом.
async fn wait_redirect(listener: &TcpListener) -> Result<(String, String), String> {
    loop {
        let (mut sock, _) = listener.accept().await.map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; 8192];
        let n = sock.read(&mut buf).await.unwrap_or(0);
        let head = String::from_utf8_lossy(&buf[..n]).to_string();
        let path = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/").to_string();
        let url = url::Url::parse(&format!("http://localhost{path}")).map_err(|e| e.to_string())?;
        let get = |k: &str| url.query_pairs().find(|(n, _)| n == k).map(|(_, v)| v.into_owned());
        let (code, state, err) = (get("code"), get("state"), get("error"));
        if code.is_none() && err.is_none() {
            // фавиконка и прочие запросы браузера
            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            continue;
        }
        let ok = code.is_some();
        let body = format!(
            "<!doctype html><meta charset=utf-8><title>Загрузчик</title>\
             <body style=\"font-family:Segoe UI,sans-serif;padding:48px;color:#18181B\">\
             <h2>{}</h2><p>Можно закрыть эту вкладку и вернуться в приложение.</p></body>",
            if ok { "Вход выполнен" } else { "Вход отменён" }
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(resp.as_bytes()).await;
        let _ = sock.shutdown().await;
        return match (code, state) {
            (Some(c), Some(s)) => Ok((c, s)),
            _ => Err(format!("Вход отменён: {}", err.unwrap_or_default())),
        };
    }
}

#[derive(Debug)]
struct HttpError(String);

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HttpError {}

/// HTTP-клиент для oauth2 поверх нашего reqwest.
async fn send(http: reqwest::Client, req: oauth2::HttpRequest) -> Result<oauth2::HttpResponse, HttpError> {
    let (parts, body) = req.into_parts();
    let method = reqwest::Method::from_bytes(parts.method.as_str().as_bytes()).map_err(|e| HttpError(e.to_string()))?;
    let mut rb = http.request(method, parts.uri.to_string()).timeout(Duration::from_secs(30)).body(body);
    for (k, v) in parts.headers.iter() {
        rb = rb.header(k.as_str(), v.as_bytes());
    }
    let resp = rb.send().await.map_err(|e| HttpError(e.to_string()))?;
    let mut out = oauth2::http::Response::builder().status(resp.status().as_u16());
    for (k, v) in resp.headers() {
        out = out.header(k.as_str(), v.as_bytes());
    }
    let bytes = resp.bytes().await.map_err(|e| HttpError(e.to_string()))?;
    out.body(bytes.to_vec()).map_err(|e| HttpError(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_token_is_stored_without_access() {
        let short = Stored { access: "a".repeat(100), refresh: Some("r".repeat(64)), expires_at: Some(1) };
        assert_eq!(to_store(&short), serde_json::to_string(&short).unwrap());
        let long = Stored { access: "a".repeat(1400), refresh: Some("r".repeat(64)), expires_at: Some(1) };
        let s = to_store(&long);
        assert!(s.encode_utf16().count() <= SECRET_MAX);
        let back: Stored = serde_json::from_str(&s).unwrap();
        assert!(back.access.is_empty());
        assert_eq!(back.refresh, long.refresh);
    }
}

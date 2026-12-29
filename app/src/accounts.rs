//! Личные Диски Яндекса — отдельный OAuth-токен на каждый uid.
//! Аккаунты Google и Dropbox: вход через браузер (OAuth с PKCE и редиректом на localhost),
//! токены — в диспетчере учётных данных Windows (keyring), не открытым текстом.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use gydm_core::ProviderId;
use gydm_core::provider::AuthSource;
use gydm_core::settings::{Settings, YandexAccount};
use gydm_providers::yandex::disk::{Disk, Profile};
use oauth2::basic::{BasicClient, BasicErrorResponseType};
use oauth2::{
    AuthUrl, AuthorizationCode, AuthorizationRequest, ClientId, ClientSecret, CsrfToken, PkceCodeChallenge,
    RedirectUrl, RefreshToken, RequestTokenError, Scope, TokenResponse, TokenUrl,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const KEYRING_SERVICE: &str = "gydm";
/// Порт для Dropbox: адрес редиректа нужно заранее вписать в настройки приложения Dropbox.
pub const DROPBOX_PORT: u16 = 47863;
const YANDEX_PORT: u16 = 47864;

pub fn yandex_redirect() -> String {
    format!("http://127.0.0.1:{YANDEX_PORT}/")
}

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
    // Только подключённые uid. None означает, что токен ещё не читали из связки ключей.
    yandex: tokio::sync::Mutex<HashMap<String, Option<String>>>,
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
        ProviderId::Yandex => Endpoints {
            auth: "https://oauth.yandex.ru/authorize",
            token: "https://oauth.yandex.ru/token",
            scopes: &["cloud_api:disk.info", "cloud_api:disk.read", "cloud_api:disk.write"],
        },
        _ => Endpoints {
            auth: "https://www.dropbox.com/oauth2/authorize",
            token: "https://api.dropboxapi.com/oauth2/token",
            scopes: &["files.metadata.read", "files.content.read", "sharing.read"],
        },
    }
}

fn authorization_url(p: ProviderId, mut req: AuthorizationRequest<'_>) -> (url::Url, CsrfToken) {
    for scope in endpoints(p).scopes {
        req = req.add_scope(Scope::new((*scope).into()));
    }
    match p {
        ProviderId::GDrive => req.add_extra_param("access_type", "offline").add_extra_param("prompt", "consent"),
        ProviderId::Yandex => {
            // Приложению нужен доступ к портрету в Яндекс OAuth, пользователь может отказать в нём.
            req.add_extra_param("force_confirm", "yes").add_extra_param("optional_scope", "login:avatar")
        }
        _ => req.add_extra_param("token_access_type", "offline"),
    }
    .url()
}

fn scope_help(p: ProviderId) -> &'static str {
    match p {
        ProviderId::Yandex => {
            "Яндекс отклонил права (invalid_scope). Проверьте ClientID и права в Яндекс OAuth. В «Основных» нужен «Доступ к портрету пользователя», в «Дополнительных» — cloud_api:disk.read, cloud_api:disk.write и cloud_api:disk.info."
        }
        _ => "Сервис отклонил права (invalid_scope). Проверьте разрешения приложения.",
    }
}

fn check_disk_scopes(granted: Option<&[Scope]>) -> Result<(), String> {
    // Если набор прав совпадает с запрошенным, ответ OAuth может не содержать scope.
    let Some(granted) = granted else { return Ok(()) };
    for &required in endpoints(ProviderId::Yandex).scopes {
        if !granted.iter().any(|s| s.as_str() == required) {
            return Err(format!(
                "Яндекс не выдал право {required}. Добавьте его в «Дополнительных» в Яндекс OAuth, сохраните изменения и войдите повторно."
            ));
        }
    }
    Ok(())
}

fn disk_entry(uid: &str) -> keyring::Result<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, &format!("yandex-{uid}"))
}

impl Accounts {
    pub async fn connect_disk(
        &self,
        id: String,
        cancel: tokio::sync::oneshot::Receiver<()>,
    ) -> Result<Profile, String> {
        let (token, profile) = tokio::select! {
            _ = cancel => return Err("Вход отменён.".into()),
            r = self.authorize_disk(id) => r?,
        };
        // После подтверждения сохраняем ключ и обновляем кэш одной операцией.
        let mut tokens = self.yandex.lock().await;
        let uid = profile.account.uid.clone();
        let secret = token.clone();
        tokio::task::spawn_blocking(move || disk_entry(&uid)?.set_password(&secret))
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or("Не удалось сохранить токен в системном хранилище ключей.")?;
        tokens.insert(profile.account.uid.clone(), Some(token));
        Ok(profile)
    }

    async fn authorize_disk(&self, id: String) -> Result<(String, Profile), String> {
        let token = self.authorize(ProviderId::Yandex, id, None).await?.access;
        let disk = Disk::new(self.http.clone(), &token).map_err(|e| e.to_string())?;
        let profile = disk.profile().await.map_err(|e| e.to_string())?;
        // Проверяем также доступ к файлам перед заменой уже рабочего токена.
        disk.check_read().await.map_err(|e| e.to_string())?;
        Ok((token, profile))
    }

    pub async fn disconnect_disk(&self, uid: String) -> Result<(), String> {
        let mut tokens = self.yandex.lock().await;
        let key = uid.clone();
        let removed = tokio::task::spawn_blocking(move || disk_entry(&key)?.delete_credential()).await;
        if !matches!(removed, Ok(Ok(()) | Err(keyring::Error::NoEntry))) {
            return Err("Не удалось удалить токен из системного хранилища ключей.".into());
        }
        tokens.remove(&uid);
        Ok(())
    }

    pub async fn disk(&self, owner: &YandexAccount) -> Result<Disk, String> {
        let token = self.yandex_token(&owner.uid).await.ok_or("Подключите этот аккаунт заново.")?;
        Disk::new(self.http.clone(), &token).map_err(|e| e.to_string())
    }

    pub fn new(http: reqwest::Client, settings: &Settings) -> Self {
        let mut connected = HashMap::new();
        for p in [ProviderId::GDrive, ProviderId::Dropbox] {
            connected.insert(p, load(p).is_some());
        }
        Accounts {
            http,
            keys: Mutex::new(Keys::from_settings(settings)),
            yandex: tokio::sync::Mutex::new(settings.yandex_accounts.iter().map(|a| (a.uid.clone(), None)).collect()),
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

    /// Общий для трёх сервисов вход в системном браузере с PKCE (S256).
    async fn authorize(&self, p: ProviderId, id: String, secret: Option<String>) -> Result<Stored, String> {
        if id.is_empty() {
            return Err(format!(
                "Для входа в {} нужен ключ приложения. Впишите его в Настройках → Аккаунты.",
                p.title()
            ));
        }
        let listener = match p {
            ProviderId::Yandex => TcpListener::bind(("127.0.0.1", YANDEX_PORT)).await,
            ProviderId::Dropbox => TcpListener::bind(("127.0.0.1", DROPBOX_PORT)).await,
            _ => TcpListener::bind(("127.0.0.1", 0)).await,
        }
        .map_err(|e| format!("Не получилось открыть порт для входа: {e}"))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let redirect = match p {
            ProviderId::Yandex => yandex_redirect(),
            ProviderId::Dropbox => dropbox_redirect(),
            _ => format!("http://127.0.0.1:{port}/"),
        };
        let ep = endpoints(p);
        let mut client = BasicClient::new(ClientId::new(id))
            .set_auth_uri(AuthUrl::new(ep.auth.into()).map_err(|e| e.to_string())?)
            .set_token_uri(TokenUrl::new(ep.token.into()).map_err(|e| e.to_string())?)
            .set_redirect_uri(RedirectUrl::new(redirect).map_err(|e| e.to_string())?);
        if let Some(s) = secret {
            client = client.set_client_secret(ClientSecret::new(s));
        }
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let req = client.authorize_url(CsrfToken::new_random).set_pkce_challenge(challenge);
        let (url, csrf) = authorization_url(p, req);
        if !crate::platform::open_url(url.as_str()) {
            return Err("Не открылся браузер для входа.".into());
        }

        let code =
            tokio::time::timeout(Duration::from_secs(300), wait_redirect(&listener, csrf.secret(), scope_help(p)))
                .await
                .map_err(|_| "Вход не завершён за 5 минут.".to_string())??;
        let http = self.http.clone();
        let token = client
            .exchange_code(AuthorizationCode::new(code))
            .set_pkce_verifier(verifier)
            .request_async(&move |r| send(http.clone(), r))
            .await
            .map_err(|err| {
                if let RequestTokenError::ServerResponse(response) = &err
                    && *response.error() == BasicErrorResponseType::InvalidScope
                {
                    return scope_help(p).to_owned();
                }
                format!("{} не выдал доступ. Проверьте ClientID и адрес возврата в настройках приложения.", p.title())
            })?;
        if p == ProviderId::Yandex {
            check_disk_scopes(token.scopes().map(Vec::as_slice))?;
        }
        Ok(Stored {
            access: token.access_token().secret().clone(),
            refresh: token.refresh_token().map(|r| r.secret().clone()),
            expires_at: token.expires_in().map(|d| chrono::Utc::now().timestamp() + d.as_secs() as i64),
        })
    }

    pub async fn connect(&self, p: ProviderId) -> Result<(), String> {
        let (id, secret) = self.client_id(p);
        let stored = self.authorize(p, id, secret).await?;
        let mut slot = self.live.get(&p).ok_or("Сервис не поддерживается")?.lock().await;
        let saved = save(p, &stored);
        *slot = Some(Live {
            access: stored.access.clone(),
            refresh: stored.refresh.clone(),
            expires: stored
                .expires_at
                .map(|t| Instant::now() + Duration::from_secs((t - chrono::Utc::now().timestamp()).max(0) as u64)),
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
    async fn yandex_token(&self, uid: &str) -> Option<String> {
        let mut tokens = self.yandex.lock().await;
        let slot = tokens.get_mut(uid)?;
        if slot.is_none() {
            let key = uid.to_owned();
            *slot = tokio::task::spawn_blocking(move || disk_entry(&key)?.get_password()).await.ok()?.ok();
        }
        slot.clone()
    }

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
async fn wait_redirect(listener: &TcpListener, expected: &str, scope_error: &str) -> Result<String, String> {
    loop {
        let (mut sock, _) = listener.accept().await.map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; 8192];
        let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(3), sock.read(&mut buf)).await else { continue };
        let head = String::from_utf8_lossy(&buf[..n]).to_string();
        let path = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/").to_string();
        let Ok(url) = url::Url::parse(&format!("http://localhost{path}")) else { continue };
        let get = |k: &str| url.query_pairs().find(|(n, _)| n == k).map(|(_, v)| v.into_owned());
        let (code, state, err) = (get("code"), get("state"), get("error"));
        if !head.starts_with("GET /?") || state.as_deref() != Some(expected) || (code.is_none() && err.is_none()) {
            // фавиконка и прочие запросы браузера
            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            continue;
        }
        // Текст от провайдера не включаем в HTML и не записываем в журнал.
        let (title, message, result) = match (err.as_deref(), code) {
            (Some("invalid_scope"), _) => ("Не удалось войти", scope_error, Err(scope_error.to_owned())),
            (None, Some(code)) if !code.is_empty() => ("Ответ получен", "", Ok(code)),
            _ => ("Вход отменён", "", Err("Вход отменён.".to_owned())),
        };
        let body = format!(
            "<!doctype html><meta charset=utf-8><title>Загрузчик</title>\
             <body style=\"font-family:Segoe UI,sans-serif;padding:48px;color:#18181B\">\
             <h2>{title}</h2><p>{message}</p><p>Можно закрыть эту вкладку и вернуться в GYDM.</p></body>"
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(resp.as_bytes()).await;
        let _ = sock.shutdown().await;
        return result;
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
    fn disk_requests_all_three_disk_rights_and_an_optional_portrait() {
        let client = BasicClient::new(ClientId::new("app".into()))
            .set_auth_uri(AuthUrl::new(endpoints(ProviderId::Yandex).auth.into()).unwrap());
        let (url, _) = authorization_url(ProviderId::Yandex, client.authorize_url(CsrfToken::new_random));
        let params: HashMap<_, _> = url.query_pairs().collect();
        let mut scopes: Vec<_> = params["scope"].split_whitespace().collect();
        scopes.sort_unstable();
        assert_eq!(scopes, ["cloud_api:disk.info", "cloud_api:disk.read", "cloud_api:disk.write"]);
        assert_eq!(params["optional_scope"], "login:avatar");
        assert_eq!(params["force_confirm"], "yes");
    }

    #[test]
    fn disk_checks_reported_permissions_before_replacing_the_token() {
        let mut granted = vec![Scope::new("cloud_api:disk.info".into()), Scope::new("cloud_api:disk.read".into())];
        assert!(check_disk_scopes(Some(&granted)).unwrap_err().contains("cloud_api:disk.write"));
        granted.push(Scope::new("cloud_api:disk.write".into()));
        assert!(check_disk_scopes(Some(&granted)).is_ok());
        granted.push(Scope::new("login:avatar".into()));
        assert!(check_disk_scopes(Some(&granted)).is_ok());
        assert!(check_disk_scopes(None).is_ok());
    }

    #[tokio::test]
    async fn invalid_scope_offers_specific_help_only_for_current_login() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let help = scope_help(ProviderId::Yandex);
        let callback = tokio::spawn(async move { wait_redirect(&listener, "current", help).await });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let stale = client.get(format!("http://{addr}/?error=invalid_scope&state=old")).send().await.unwrap();
        assert_eq!(stale.status(), 404);
        let r = client
            .get(format!("http://{addr}/?error=invalid_scope&error_description=untrusted&state=current"))
            .send()
            .await
            .unwrap();
        let body = r.text().await.unwrap();
        assert!(!body.contains("untrusted"));
        assert!(body.contains(help));
        assert!(help.contains("Доступ к портрету пользователя") && help.contains("cloud_api:disk.write"));
        assert_eq!(callback.await.unwrap().unwrap_err(), help);
    }

    #[tokio::test]
    async fn redirect_only_accepts_the_current_login() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let callback = tokio::spawn(async move { wait_redirect(&listener, "current", "invalid_scope").await });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for query in ["favicon.ico", "?code=wrong&state=previous", "?code=no-state"] {
            let r = client.get(format!("http://{addr}/{query}")).send().await.unwrap();
            assert_eq!(r.status(), 404);
        }
        let r = client.get(format!("http://{addr}/?code=ok%2B123&state=current")).send().await.unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["cache-control"], "no-store");
        assert!(!r.text().await.unwrap().contains("ok+123"));
        assert_eq!(callback.await.unwrap().unwrap(), "ok+123");
    }

    #[tokio::test]
    async fn redirect_handles_denied_login() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let callback = tokio::spawn(async move { wait_redirect(&listener, "expected", "invalid_scope").await });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        client.get(format!("http://{addr}/?error=access_denied&state=expected")).send().await.unwrap();
        assert!(callback.await.unwrap().is_err());
    }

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

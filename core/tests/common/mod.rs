//! Тестовый HTTP-сервер файлов, который умеет рвать связь, игнорировать Range,
//! отдавать HTML и коды ошибок, и тестовый сервис поверх него.

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use gydm_core::engine::{Command, EngineBuilder, EngineHandle, Event, Timing};
use gydm_core::provider::{Ctx, Provider};
use gydm_core::store::Store;
use gydm_core::{DirectUrl, LinkKind, LinkRef, ProviderId, RemoteFile, RemoteNode, Result, Tree};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc::UnboundedReceiver;
use url::Url;

#[derive(Default, Clone)]
pub struct Behavior {
    /// Оборвать ответ после стольких байт тела — столько раз подряд.
    pub drop_after: Option<u64>,
    pub drop_times: u32,
    /// Отвечать 200 и всем файлом на запрос с Range.
    pub ignore_range: bool,
    /// Отдавать HTML вместо файла.
    pub html: bool,
    /// Ответить этим кодом столько раз подряд.
    pub status: Option<(u16, u32)>,
    /// Пауза после каждых 64 КБ.
    pub slow: Option<Duration>,
    /// Врать в Content-Length (+1).
    pub wrong_length: bool,
}

#[derive(Default)]
pub struct ServerState {
    pub files: HashMap<String, Vec<u8>>,
    pub behavior: Behavior,
    /// (путь, начало Range)
    pub requests: Vec<(String, Option<u64>)>,
}

#[derive(Clone)]
pub struct FileServer {
    pub port: u16,
    pub state: Arc<Mutex<ServerState>>,
}

impl FileServer {
    pub async fn start() -> FileServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(ServerState::default()));
        let st = state.clone();
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else { break };
                let st = st.clone();
                tokio::spawn(async move {
                    let _ = serve(sock, st).await;
                });
            }
        });
        FileServer { port, state }
    }

    pub fn add(&self, path: &str, data: Vec<u8>) {
        self.state.lock().unwrap().files.insert(path.to_string(), data);
    }

    pub fn behave(&self, f: impl FnOnce(&mut Behavior)) {
        f(&mut self.state.lock().unwrap().behavior);
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}/{}", self.port, path.trim_start_matches('/'))
    }

    pub fn requests(&self) -> Vec<(String, Option<u64>)> {
        self.state.lock().unwrap().requests.clone()
    }
}

async fn serve(mut sock: tokio::net::TcpStream, st: Arc<Mutex<ServerState>>) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = sock.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let head = String::from_utf8_lossy(&buf).to_string();
    let mut lines = head.lines();
    let first = lines.next().unwrap_or("");
    let raw = first.split_whitespace().nth(1).unwrap_or("/").trim_start_matches('/');
    let path = percent_decode(raw);
    let mut range = None;
    let mut range_end: Option<u64> = None;
    for l in lines {
        if let Some(v) = l.strip_prefix("Range:").or_else(|| l.strip_prefix("range:")) {
            let v = v.trim().trim_start_matches("bytes=");
            let mut it = v.split('-');
            range = it.next().and_then(|s| s.parse::<u64>().ok());
            range_end = it.next().and_then(|s| s.trim().parse::<u64>().ok());
        }
    }
    let (data, b) = {
        let mut s = st.lock().unwrap();
        s.requests.push((path.clone(), range));
        let b = s.behavior.clone();
        if let Some((code, n)) = s.behavior.status
            && n > 0
        {
            s.behavior.status = if n > 1 { Some((code, n - 1)) } else { None };
        }
        if b.drop_after.is_some() && b.drop_times > 0 {
            s.behavior.drop_times -= 1;
            if s.behavior.drop_times == 0 {
                s.behavior.drop_after = None;
            }
        }
        (s.files.get(&path).cloned(), b)
    };
    if let Some((code, n)) = b.status
        && n > 0
    {
        let resp = format!("HTTP/1.1 {code} Err\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        sock.write_all(resp.as_bytes()).await?;
        return Ok(());
    }
    let Some(data) = data else {
        sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
        return Ok(());
    };
    if b.html {
        let body = b"<html><body>Download limit exceeded</body></html>";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        sock.write_all(resp.as_bytes()).await?;
        sock.write_all(body).await?;
        return Ok(());
    }
    let total = data.len() as u64;
    let (start, status) = match range {
        Some(r) if !b.ignore_range && r < total => (r, "206 Partial Content"),
        Some(r) if !b.ignore_range && r >= total => {
            sock.write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await?;
            return Ok(());
        }
        _ => (0, "200 OK"),
    };
    let stop = match range_end {
        Some(e) if status.starts_with("206") => (e + 1).min(total),
        _ => total,
    };
    let body = &data[start as usize..stop as usize];
    let len = body.len() as u64 + if b.wrong_length { 1 } else { 0 };
    let mut resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nContent-Length: {len}\r\nConnection: close\r\n"
    );
    if status.starts_with("206") {
        resp.push_str(&format!("Content-Range: bytes {start}-{}/{total}\r\n", stop - 1));
    }
    resp.push_str("\r\n");
    sock.write_all(resp.as_bytes()).await?;
    let limit = match (b.drop_after, b.drop_times > 0) {
        (Some(d), true) => d.min(body.len() as u64) as usize,
        _ => body.len(),
    };
    for chunk in body[..limit].chunks(64 * 1024) {
        sock.write_all(chunk).await?;
        if let Some(d) = b.slow {
            tokio::time::sleep(d).await;
        }
    }
    if limit < body.len() {
        // обрыв: закрываем соединение без остатка тела
        let _ = sock.shutdown().await;
        return Ok(());
    }
    sock.flush().await?;
    Ok(())
}

/// Тестовый сервис: ссылки вида https://fake.test/<что угодно>.
pub struct FakeProvider {
    pub tree: Mutex<Tree>,
    pub server: FileServer,
}

#[async_trait]
impl Provider for FakeProvider {
    fn id(&self) -> ProviderId {
        ProviderId::Yandex
    }

    fn parse(&self, url: &Url) -> Option<LinkRef> {
        (url.host_str() == Some("fake.test")).then(|| LinkRef {
            provider: ProviderId::Yandex,
            url: url.to_string(),
            key: url.path().to_string(),
            base: String::new(),
            kind: LinkKind::Unknown,
        })
    }

    async fn list(&self, _ctx: &Ctx, _link: &LinkRef) -> Result<Tree> {
        Ok(self.tree.lock().unwrap().clone())
    }

    async fn resolve(&self, _ctx: &Ctx, _link: &LinkRef, file: &RemoteFile) -> Result<DirectUrl> {
        Ok(DirectUrl::get(self.server.url(&file.remote)))
    }
}

pub fn data(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| ((i as u64 * 31 + seed as u64 * 7) % 251) as u8).collect()
}

pub fn file(name: &str, server: &FileServer, bytes: Vec<u8>) -> RemoteNode {
    let n = RemoteNode::file(name, name, Some(bytes.len() as u64));
    server.add(name, bytes);
    n
}

pub fn fast_timing() -> Timing {
    Timing {
        retry_delay: Duration::from_millis(50),
        timeout: Duration::from_secs(3),
        tick: Duration::from_millis(50),
        fail_limit: 3,
        limit_retry: Duration::from_secs(3600),
    }
}

pub struct TestEngine {
    pub handle: EngineHandle,
    pub events: UnboundedReceiver<Event>,
    pub join: tokio::task::JoinHandle<()>,
    pub log: Vec<String>,
}

impl TestEngine {
    pub fn start(provider: Arc<FakeProvider>, store: Option<Store>, settings: gydm_core::settings::Settings) -> Self {
        let mut b = EngineBuilder::new(vec![provider]).settings(settings).timing(fast_timing());
        if let Some(s) = store {
            b = b.store(s);
        }
        let (handle, events, join) = b.spawn();
        TestEngine { handle, events, join, log: Vec::new() }
    }

    pub fn send(&self, c: Command) {
        self.handle.send(c);
    }

    /// Ждать событие, подходящее под условие (журнал собирается по дороге).
    pub async fn wait_for<T>(&mut self, secs: u64, mut f: impl FnMut(&Event) -> Option<T>) -> T {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        loop {
            let ev = tokio::time::timeout_at(deadline, self.events.recv())
                .await
                .unwrap_or_else(|_| panic!("не дождался события; журнал:\n{}", self.log.join("\n")))
                .expect("движок закрылся");
            if let Event::Log(e) = &ev {
                self.log.push(e.text.clone());
            }
            if let Some(v) = f(&ev) {
                return v;
            }
        }
    }

    pub async fn shutdown(self) {
        self.handle.send(Command::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(10), self.join).await;
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

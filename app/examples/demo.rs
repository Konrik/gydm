//! Демо без интернета: подставные сервисы и локальный медленный сервер.
//! Очередь как в макете B: Mail.ru качается, Dropbox на паузе, Яндекс в очереди,
//! Google упёрся в лимит, одна загрузка уже готова.
//!
//! Запуск: `cargo run -p gydm --example demo` (данные — во временной папке).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use gydm_core::engine::{Command, StartOpts};
use gydm_core::provider::{Ctx, Provider};
use gydm_core::settings::{Paths, Settings};
use gydm_core::{ConflictMode, DirectUrl, LinkKind, LinkRef, ProviderId, RemoteFile, RemoteNode, Result, Tree};
use slint::ComponentHandle;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::Url;

const MB: u64 = 1024 * 1024;

struct Demo {
    id: ProviderId,
    host: &'static str,
    /// Дерево по пути ссылки.
    trees: Vec<(&'static str, Tree)>,
    port: u16,
}

#[async_trait]
impl Provider for Demo {
    fn id(&self) -> ProviderId {
        self.id
    }

    fn parse(&self, url: &Url) -> Option<LinkRef> {
        (url.host_str() == Some(self.host)).then(|| LinkRef {
            provider: self.id,
            url: url.to_string(),
            key: url.path().to_string(),
            base: String::new(),
            kind: LinkKind::Unknown,
        })
    }

    async fn list(&self, ctx: &Ctx, link: &LinkRef) -> Result<Tree> {
        ctx.set_status("Читаю список… папок: 1, файлов: 9".to_string());
        tokio::time::sleep(Duration::from_millis(600)).await;
        let t = self.trees.iter().find(|(k, _)| link.key.contains(k)).unwrap_or(&self.trees[0]);
        Ok(t.1.clone())
    }

    async fn resolve(&self, _ctx: &Ctx, _link: &LinkRef, f: &RemoteFile) -> Result<DirectUrl> {
        let kind = if self.id == ProviderId::GDrive { "html" } else { "data" };
        Ok(DirectUrl::get(format!("http://127.0.0.1:{}/{kind}/{}", self.port, f.size.unwrap_or(0))))
    }
}

/// Сервер: /data/<размер> отдаёт байты со скоростью ~6 МБ/с, /html/… — страницу лимита.
async fn server() -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                // Range: bytes=начало-конец (конец может не быть)
                let range: Option<(u64, Option<u64>)> = head.lines().find_map(|l| {
                    let r = l.to_lowercase().strip_prefix("range: bytes=")?.trim().to_string();
                    let mut it = r.split('-');
                    let a = it.next()?.parse().ok()?;
                    let b = it.next().and_then(|x| x.parse().ok());
                    Some((a, b))
                });
                if path.starts_with("/html") {
                    let body = "<html>Download quota exceeded</html>";
                    let _ = s
                        .write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes())
                        .await;
                    return;
                }
                let size: u64 = path.rsplit('/').next().and_then(|x| x.parse().ok()).unwrap_or(0);
                let start = range.map(|r| r.0).unwrap_or(0).min(size);
                let end = range.and_then(|r| r.1).map(|e| (e + 1).min(size)).unwrap_or(size);
                let len = end.saturating_sub(start);
                let status = if range.is_some() { "206 Partial Content" } else { "200 OK" };
                let mut h = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: video/quicktime\r\nContent-Length: {len}\r\nConnection: close\r\n"
                );
                if range.is_some() {
                    h.push_str(&format!("Content-Range: bytes {start}-{}/{size}\r\n", end.max(1) - 1));
                }
                h.push_str("\r\n");
                if s.write_all(h.as_bytes()).await.is_err() {
                    return;
                }
                let chunk = vec![7u8; 64 * 1024];
                let mut left = len;
                while left > 0 {
                    let n = left.min(chunk.len() as u64) as usize;
                    if s.write_all(&chunk[..n]).await.is_err() {
                        return;
                    }
                    left -= n as u64;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });
        }
    });
    port
}

fn f(name: &str, size: u64) -> RemoteNode {
    RemoteNode::file(name, name, Some(size))
}

fn main() {
    let tmp = std::env::temp_dir().join(format!("gydm-demo-{}", std::process::id()));
    let paths = Paths::new(tmp.join("data"));
    // GYDM_DEMO_DL — своя папка загрузок (для скриншотов README)
    let dl = std::env::var("GYDM_DEMO_DL").map(std::path::PathBuf::from).unwrap_or_else(|_| tmp.join("Загрузки"));
    std::fs::create_dir_all(&dl).unwrap();
    let mut st = Settings::load(&paths.settings);
    st.download_dir = dl.clone();
    st.files_at_once = 2;
    st.jobs_at_once = 2;
    st.use_clipboard = false;
    st.notify = std::env::var("GYDM_DEMO_NOTIFY").as_deref() == Ok("1");
    if std::env::var("GYDM_DEMO_DARK").is_ok() {
        st.theme = gydm_core::settings::Theme::Dark;
    }
    st.save(&paths.settings).unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let port = rt.block_on(server());
    // сервер живёт в отдельном рантайме до конца демо
    std::mem::forget(rt);

    let mail = Tree {
        name: "Интервью_съёмка".into(),
        single_file: false,
        items: vec![
            RemoteNode::dir(
                "footage",
                "footage",
                vec![
                    f("1124.mov", 40 * MB),
                    f("Интервью_часть1.mov", 24 * MB),
                    f("0410.mov", 18 * MB),
                    f("3641.mov", 160 * MB),
                    f("3651.mov", 150 * MB),
                    f("3702.mov", 180 * MB),
                    f("3718.mov", 220 * MB),
                ],
            ),
            f("notes.txt", 2048),
        ],
        note: None,
    };
    let dropbox = Tree {
        name: "Графика_v3".into(),
        items: (1..=12).map(|i| f(&format!("shot_{i:02}.exr"), 30 * MB)).collect(),
        ..Default::default()
    };
    let yandex = Tree {
        name: "Съёмка_день_2".into(),
        items: (1..=4)
            .map(|d| {
                RemoteNode::dir(
                    format!("{d} камера"),
                    format!("c{d}"),
                    (1..=28).map(|i| f(&format!("A00{d}_{i:03}.mov"), 4 * MB)).collect(),
                )
            })
            .collect(),
        ..Default::default()
    };
    let google = Tree {
        name: "Музыка_финал".into(),
        items: vec![f("mix_v7.wav", 60 * MB), f("stems.zip", 80 * MB)],
        ..Default::default()
    };
    let done = Tree {
        name: "Исходники_звук".into(), items: vec![f("room_tone.wav", 3 * MB)], ..Default::default()
    };

    let providers: Vec<Arc<dyn Provider>> = vec![
        Arc::new(Demo { id: ProviderId::MailRu, host: "cloud.mail.ru", trees: vec![("", mail)], port }),
        Arc::new(Demo { id: ProviderId::Dropbox, host: "www.dropbox.com", trees: vec![("", dropbox)], port }),
        Arc::new(Demo {
            id: ProviderId::Yandex,
            host: "disk.yandex.ru",
            trees: vec![("day2", yandex), ("sound", done)],
            port,
        }),
        Arc::new(Demo { id: ProviderId::GDrive, host: "drive.google.com", trees: vec![("", google)], port }),
    ];

    let mut later = st.clone();
    later.jobs_at_once = 1;
    let opts = RunOptionsBuilder { dl, paths, providers, later };
    opts.run();
}

struct RunOptionsBuilder {
    dl: std::path::PathBuf,
    paths: Paths,
    providers: Vec<Arc<dyn Provider>>,
    later: Settings,
}

impl RunOptionsBuilder {
    fn run(self) {
        let dl = self.dl.clone();
        let o = gydm::RunOptions {
            providers: self.providers,
            paths: self.paths,
            after_start: Some(Box::new(move |ui, engine, rt| {
                let scene = std::env::var("GYDM_DEMO_SCENE").unwrap_or_default();
                if scene == "empty" {
                    return;
                }
                if scene == "settings" {
                    let w = ui.as_weak();
                    slint::Timer::single_shot(Duration::from_millis(300), move || {
                        w.upgrade().unwrap().invoke_open_settings();
                    });
                    return;
                }
                if scene == "new" {
                    let w = ui.as_weak();
                    slint::Timer::single_shot(Duration::from_millis(300), move || {
                        let ui = w.upgrade().unwrap();
                        ui.invoke_new_download();
                        ui.set_new_link("https://cloud.mail.ru/public/Demo/Interview".into());
                        ui.invoke_new_link_edited("https://cloud.mail.ru/public/Demo/Interview".into());
                        ui.invoke_new_open();
                    });
                    let w = ui.as_weak();
                    slint::Timer::single_shot(Duration::from_millis(2500), move || {
                        let ui = w.upgrade().unwrap();
                        // снять галочку с notes.txt — как в макете
                        ui.invoke_toggle(8, false);
                    });
                    return;
                }
                if std::env::var("GYDM_DEMO_TOGGLE").is_ok() {
                    // снять notes.txt и отметить заново — появится строка «Применить»
                    let w = ui.as_weak();
                    slint::Timer::single_shot(Duration::from_millis(6000), move || {
                        let ui = w.upgrade().unwrap();
                        ui.invoke_toggle(8, false);
                        ui.invoke_toggle(3, false);
                    });
                }
                let start = |now| {
                    Some(StartOpts {
                        dest: dl.clone(),
                        make_sub: true,
                        conflict: ConflictMode::Resume,
                        now,
                        ignore_space: true,
                    })
                };
                if scene == "notify" {
                    engine.send(Command::AddLink { url: "https://disk.yandex.ru/d/sound".into(), start: start(true) });
                    return;
                }
                for (url, now) in [
                    ("https://disk.yandex.ru/d/sound", false),
                    ("https://drive.google.com/drive/folders/music", false),
                    ("https://cloud.mail.ru/public/Demo/Interview", false),
                    ("https://www.dropbox.com/scl/fo/grafika", false),
                    ("https://disk.yandex.ru/d/day2", false),
                ] {
                    engine.send(Command::AddLink { url: url.into(), start: start(now) });
                }
                let e = engine.clone();
                let later = self.later.clone();
                rt.spawn(async move {
                    // Dropbox — на паузу, Яндекс ждёт в очереди
                    tokio::time::sleep(Duration::from_millis(4000)).await;
                    e.send(Command::SetSettings(Box::new(later)));
                    e.send(Command::Pause { job: 4 });
                    e.send(Command::Move { job: 3, to: 0 });
                    e.send(Command::Move { job: 4, to: 1 });
                    e.send(Command::Move { job: 5, to: 2 });
                    e.send(Command::Move { job: 2, to: 3 });
                });
            })),
        };
        if let Err(e) = gydm::run(o) {
            eprintln!("{e}");
        }
    }
}

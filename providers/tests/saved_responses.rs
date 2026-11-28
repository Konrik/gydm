//! Разбор ответов сервисов на сохранённых ответах (локальный wiremock).

use gydm_core::provider::{Ctx, Provider};
use gydm_core::{Error, LinkRef, RemoteFile};
use gydm_providers::mailru::MailRu;
use gydm_providers::yandex::Yandex;
use serde_json::json;
use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn ctx() -> Ctx {
    let mut c = Ctx::new(reqwest::Client::new());
    c.retry_delay = std::time::Duration::from_millis(20);
    c
}

fn link(p: &dyn Provider, url: &str) -> LinkRef {
    p.parse(&gydm_core::provider::normalize_input(url).unwrap()).unwrap()
}

#[tokio::test]
async fn yandex_tree_pages_and_download() {
    let srv = MockServer::start().await;
    let api = format!("{}/v1/disk/public/resources", srv.uri());
    let key = "https://disk.yandex.ru/d/KEY";
    let items: Vec<_> = (0..200)
        .map(|i| json!({"type": "file", "name": format!("{i}.jpg"), "path": format!("/{i}.jpg"), "size": i}))
        .collect();
    Mock::given(method("GET"))
        .and(path("/v1/disk/public/resources"))
        .and(query_param("public_key", key))
        .and(query_param("offset", "0"))
        .and(query_param_is_missing("path"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "dir", "name": "Съёмка", "path": "/",
            "_embedded": {"items": items, "total": 202}
        })))
        .mount(&srv)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/disk/public/resources"))
        .and(query_param("offset", "200"))
        .and(query_param_is_missing("path"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "dir", "name": "Съёмка",
            "_embedded": {"items": [
                {"type": "dir", "name": "1 серия", "path": "/1 серия"},
                {"type": "file", "name": "a.mov", "path": "/a.mov", "size": 10, "md5": "abc", "sha256": "def"}
            ], "total": 202}
        })))
        .mount(&srv)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/disk/public/resources"))
        .and(query_param("path", "/1 серия"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "dir", "name": "1 серия",
            "_embedded": {"items": [{"type": "file", "name": "b.mov", "path": "/1 серия/b.mov", "size": 7}], "total": 1}
        })))
        .mount(&srv)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/disk/public/resources/download"))
        .and(query_param("path", "/1 серия/b.mov"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"href": "https://downloader.disk.yandex.ru/x"})))
        .mount(&srv)
        .await;

    let y = Yandex::with_api(api);
    let l = link(&y, key);
    let c = ctx();
    let tree = y.list(&c, &l).await.unwrap();
    assert_eq!(tree.name, "Съёмка");
    assert!(!tree.single_file);
    assert_eq!(tree.items.len(), 202);
    let d = tree.items.iter().find(|n| n.is_dir).unwrap();
    assert_eq!(d.children[0].remote, "/1 серия/b.mov");
    let a = tree.items.iter().find(|n| n.name == "a.mov").unwrap();
    assert_eq!((a.size, a.md5.as_deref()), (Some(10), Some("abc")));
    let f = RemoteFile { name: "b.mov".into(), remote: "/1 серия/b.mov".into(), size: Some(7) };
    assert_eq!(y.resolve(&c, &l, &f).await.unwrap().url, "https://downloader.disk.yandex.ru/x");
}

#[tokio::test]
async fn yandex_single_file_and_missing_link() {
    let srv = MockServer::start().await;
    let api = format!("{}/v1/disk/public/resources", srv.uri());
    Mock::given(path("/v1/disk/public/resources"))
        .and(query_param("public_key", "https://disk.yandex.ru/i/FILE"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"type": "file", "name": "Фильм.mp4", "size": 99})),
        )
        .mount(&srv)
        .await;
    Mock::given(path("/v1/disk/public/resources"))
        .and(query_param("public_key", "https://disk.yandex.ru/d/GONE"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"error": "DiskNotFoundError"})))
        .mount(&srv)
        .await;
    let y = Yandex::with_api(api);
    let c = ctx();
    let t = y.list(&c, &link(&y, "https://disk.yandex.ru/i/FILE")).await.unwrap();
    assert!(t.single_file);
    assert_eq!(t.items[0].name, "Фильм.mp4");
    assert_eq!(t.items[0].size, Some(99));
    let e = y.list(&c, &link(&y, "https://disk.yandex.ru/d/GONE")).await.unwrap_err();
    assert!(matches!(e, Error::LinkNotFound(_)), "{e:?}");
}

#[tokio::test]
async fn yandex_waits_while_server_is_down() {
    let srv = MockServer::start().await;
    let api = format!("{}/v1/disk/public/resources", srv.uri());
    Mock::given(path("/v1/disk/public/resources"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(2)
        .mount(&srv)
        .await;
    Mock::given(path("/v1/disk/public/resources"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"type": "file", "name": "x", "size": 1})))
        .mount(&srv)
        .await;
    let y = Yandex::with_api(api);
    let statuses = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let s2 = statuses.clone();
    let mut c = ctx();
    c.provider = Some(gydm_core::ProviderId::Yandex);
    c.status = std::sync::Arc::new(move |t| s2.lock().unwrap().push(t));
    let t = y.list(&c, &link(&y, "https://disk.yandex.ru/d/K")).await.unwrap();
    assert_eq!(t.items.len(), 1);
    let st = statuses.lock().unwrap();
    assert!(st.iter().any(|s| s.starts_with("Нет связи с Яндексом")), "{st:?}");
}

#[tokio::test]
async fn mailru_falls_back_to_v2_and_uses_dispatcher() {
    let srv = MockServer::start().await;
    let api = format!("{}/api", srv.uri());
    Mock::given(path("/api/v4/public/list")).respond_with(ResponseTemplate::new(404)).mount(&srv).await;
    Mock::given(path("/api/v2/folder"))
        .and(query_param("weblink", "EZed/BJ9WHP2LU"))
        .and(header("referer", "https://cloud.mail.ru/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"body": {
            "name": "+", "kind": "folder",
            "count": {"folders": 2, "files": 1},
            "list": [
                {"name": "footage", "kind": "folder", "weblink": "EZed/BJ9WHP2LU/footage", "count": {"folders": 0, "files": 1}},
                {"name": "empty", "kind": "folder", "weblink": "EZed/BJ9WHP2LU/empty", "count": {"folders": 0, "files": 0}},
                {"name": "notes.txt", "kind": "file", "weblink": "EZed/BJ9WHP2LU/notes.txt", "size": 2048}
            ]
        }})))
        .mount(&srv)
        .await;
    Mock::given(path("/api/v2/folder"))
        .and(query_param("weblink", "EZed/BJ9WHP2LU/footage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"body": {
            "name": "footage", "kind": "folder", "count": {"folders": 0, "files": 1},
            "list": [{"name": "1124 копия.mov", "kind": "file", "weblink": "EZed/BJ9WHP2LU/footage/1124 копия.mov", "size": 3371000000u64}]
        }})))
        .mount(&srv)
        .await;
    Mock::given(path("/api/v2/dispatcher"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"body": {"weblink_get": [{"url": "https://cloclo1.cldmail.ru/public/"}]}})),
        )
        .mount(&srv)
        .await;

    let m = MailRu::with_api(api);
    let l = link(&m, "https://cloud.mail.ru/public/EZed/BJ9WHP2LU");
    let c = ctx();
    let t = m.list(&c, &l).await.unwrap();
    assert_eq!(t.name, "+");
    assert_eq!(t.items.len(), 3);
    let footage = &t.items[0];
    assert_eq!(footage.children[0].size, Some(3_371_000_000));
    assert!(t.items[1].children.is_empty());
    let f = RemoteFile { name: "1124 копия.mov".into(), remote: footage.children[0].remote.clone(), size: None };
    let d = m.resolve(&c, &l, &f).await.unwrap();
    assert_eq!(
        d.url,
        "https://cloclo1.cldmail.ru/public/EZed/BJ9WHP2LU/footage/1124%20%D0%BA%D0%BE%D0%BF%D0%B8%D1%8F.mov"
    );
    assert!(d.headers.iter().any(|(k, v)| k == "Referer" && v == "https://cloud.mail.ru/"));
}

#[tokio::test]
async fn mailru_v4_pages_by_500() {
    let srv = MockServer::start().await;
    let api = format!("{}/api", srv.uri());
    let page1: Vec<_> = (0..500)
        .map(
            |i| json!({"name": format!("{i:04}.jpg"), "type": "file", "weblink": format!("a/b/{i:04}.jpg"), "size": 1}),
        )
        .collect();
    let page2: Vec<_> = (500..620)
        .map(
            |i| json!({"name": format!("{i:04}.jpg"), "type": "file", "weblink": format!("a/b/{i:04}.jpg"), "size": 1}),
        )
        .collect();
    Mock::given(path("/api/v4/public/list"))
        .and(query_param("offset", "0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "name": "фото", "type": "folder", "count": {"folders": 0, "files": 620}, "list": page1
        })))
        .mount(&srv)
        .await;
    Mock::given(path("/api/v4/public/list"))
        .and(query_param("offset", "500"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "name": "фото", "type": "folder", "count": {"folders": 0, "files": 620}, "list": page2
        })))
        .mount(&srv)
        .await;
    let m = MailRu::with_api(api);
    let t = m.list(&ctx(), &link(&m, "https://cloud.mail.ru/public/a/b")).await.unwrap();
    assert_eq!(t.items.len(), 620);
    assert_eq!(t.name, "фото");
}

#[tokio::test]
async fn mailru_bad_link() {
    let srv = MockServer::start().await;
    let api = format!("{}/api", srv.uri());
    Mock::given(path("/api/v4/public/list")).respond_with(ResponseTemplate::new(404)).mount(&srv).await;
    Mock::given(path("/api/v2/folder")).respond_with(ResponseTemplate::new(404)).mount(&srv).await;
    let m = MailRu::with_api(api);
    let e = m.list(&ctx(), &link(&m, "https://cloud.mail.ru/public/x/y")).await.unwrap_err();
    assert!(matches!(&e, Error::LinkNotFound(t) if t.contains("код 404")), "{e:?}");
}

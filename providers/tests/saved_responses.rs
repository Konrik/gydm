//! Разбор ответов сервисов на сохранённых ответах (локальный wiremock).

use gydm_core::provider::{Ctx, Provider};
use gydm_core::{Error, LinkRef, RemoteFile};
use gydm_providers::dropbox::Dropbox;
use gydm_providers::mailru::MailRu;
use gydm_providers::yandex::Yandex;
use serde_json::json;
use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, Request as WmRequest, ResponseTemplate};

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

/// Метка в куке `t` и в заголовке `X-CSRF-Token` должна совпадать — иначе Dropbox отвечает 401.
fn csrf_ok(r: &WmRequest) -> bool {
    let h = |k: &str| r.headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let tok = h("x-csrf-token");
    !tok.is_empty() && h("cookie") == format!("t={tok}")
}

#[tokio::test]
async fn dropbox_transfer_folder_zip_and_files() {
    let srv = MockServer::start().await;
    Mock::given(method("HEAD"))
        .and(path("/t/SHORT"))
        .respond_with(ResponseTemplate::new(301).insert_header("location", format!("{}/transfer/TID", srv.uri())))
        .mount(&srv)
        .await;
    Mock::given(method("HEAD")).and(path("/transfer/TID")).respond_with(ResponseTemplate::new(200)).mount(&srv).await;
    Mock::given(method("POST"))
        .and(path("/2/file_transfers/files/list_logged_out"))
        .and(csrf_ok)
        .and(wiremock::matchers::body_json(json!({"transfer_id": "TID"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"files": [
            {"file_size": 67612523932u64, "obsolete_is_dir": true, "relative_path": "малашкин",
             "transfer_file_id": "id:DIR"},
            {"file_size": 5, "obsolete_is_dir": false, "relative_path": "доп/readme.txt",
             "transfer_file_id": "id:F1"}
        ], "total_failed_file_count": 0})))
        .mount(&srv)
        .await;
    Mock::given(method("POST"))
        .and(path("/2/file_transfers/files/download_logged_out"))
        .and(csrf_ok)
        .respond_with(|r: &WmRequest| {
            let b: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
            let fid = b["requested_files_by_id"][0].as_str().unwrap().to_string();
            ResponseTemplate::new(200)
                .set_body_json(json!({"post_params": "{}", "url": format!("https://dl.example/{fid}#")}))
        })
        .mount(&srv)
        .await;

    let d = Dropbox::default().with_web(&srv.uri());
    let l = link(&d, "https://www.dropbox.com/t/SHORT");
    let t = d.list(&ctx(), &l).await.unwrap();
    assert!(!t.single_file);
    assert_eq!(t.items.len(), 2);
    let zip = &t.items[0];
    assert_eq!(zip.name, "малашкин.zip");
    assert!(zip.unpack);
    assert!(t.note.as_deref().unwrap().contains("«малашкин»"), "{:?}", t.note);
    let readme = &t.items[1].children[0];
    assert_eq!((t.items[1].name.as_str(), readme.name.as_str(), readme.size), ("доп", "readme.txt", Some(5)));

    let f = |n: &gydm_core::RemoteNode| RemoteFile { name: n.name.clone(), remote: n.remote.clone(), size: n.size };
    let u = d.resolve(&ctx(), &l, &f(zip)).await.unwrap();
    assert_eq!(u.url, "https://dl.example/id:DIR");
    assert!(u.no_resume);
    let u = d.resolve(&ctx(), &l, &f(readme)).await.unwrap();
    assert_eq!(u.url, "https://dl.example/id:F1");
    assert!(!u.no_resume);
}

#[tokio::test]
async fn dropbox_transfer_single_folder_and_bad_link() {
    let srv = MockServer::start().await;
    Mock::given(path("/2/file_transfers/files/list_logged_out"))
        .and(wiremock::matchers::body_json(json!({"transfer_id": "ONE"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"files": [
            {"file_size": 10, "obsolete_is_dir": true, "relative_path": "Фото", "transfer_file_id": "id:D"}
        ]})))
        .mount(&srv)
        .await;
    Mock::given(path("/2/file_transfers/files/list_logged_out"))
        .respond_with(ResponseTemplate::new(400).set_body_string(
            "Error in call to API function \"file_transfers/files/list_logged_out\": Invalid transfer id",
        ))
        .mount(&srv)
        .await;
    let d = Dropbox::default().with_web(&srv.uri());
    let t = d.list(&ctx(), &link(&d, "https://www.dropbox.com/transfer/ONE")).await.unwrap();
    assert!(t.single_file);
    assert_eq!(t.name, "Фото");
    assert_eq!(t.items[0].name, "Фото.zip");
    let e = d.list(&ctx(), &link(&d, "https://www.dropbox.com/transfer/BAD")).await.unwrap_err();
    assert!(matches!(&e, Error::LinkNotFound(t) if t.contains("Передача Dropbox")), "{e:?}");
}

#[tokio::test]
async fn dropbox_child_requires_account_after_disconnect() {
    let d = Dropbox::default();
    let l = link(&d, "https://www.dropbox.com/scl/fo/key/folder?rlkey=x");
    let file = RemoteFile { name: "x".into(), remote: "/dir/x".into(), size: Some(5) };
    assert!(matches!(d.resolve(&ctx(), &l, &file).await, Err(Error::NeedAccount(_))));
}

#[tokio::test]
async fn yandex_short_intermediate_page() {
    let srv = MockServer::start().await;
    for offset in 0..2 {
        Mock::given(method("GET"))
            .and(query_param("offset", offset.to_string()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "type":"dir","name":"test","path":"/","_embedded":{"total":2,"items":[
                    {"type":"file","name":format!("x{offset}"),"path":format!("/x{offset}"),"size":1}
                ]}
            })))
            .expect(1)
            .mount(&srv)
            .await;
    }
    let y = Yandex::with_api(srv.uri());
    let t = y.list(&ctx(), &link(&y, "https://disk.yandex.ru/d/KEY")).await.unwrap();
    assert_eq!(t.items.len(), 2);
}

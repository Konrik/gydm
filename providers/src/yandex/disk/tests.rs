use super::*;
use gydm_core::{AuthSource, Provider, RemoteFile};
use serde_json::json;
use wiremock::matchers::{body_bytes, header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client() -> Client {
    Client::builder().no_proxy().build().unwrap()
}

fn mock_disk(srv: &MockServer) -> Disk {
    let mut d = Disk::new(client(), "test-access").unwrap();
    d.api = Some(srv.uri());
    d
}

struct Accounts;

#[async_trait::async_trait]
impl AuthSource for Accounts {
    async fn access_token(&self, _: ProviderId) -> Option<String> {
        panic!("нельзя брать текущий аккаунт для задания с конкретным владельцем");
    }

    async fn yandex_token(&self, uid: &str) -> Option<String> {
        match uid {
            "42" => Some("test-access".into()),
            "73" => Some("second-key".into()),
            _ => None,
        }
    }
}

#[tokio::test]
async fn account_is_pinned_and_not_exposed_in_saved_link() {
    let srv = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(header("authorization", "OAuth test-access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "user": {"uid": "42", "login": "alice"}, "used_space": 123, "total_space": 456
        })))
        .expect(1)
        .mount(&srv)
        .await;
    let mut ctx = Ctx::new(client());
    ctx.auth = Some(Arc::new(Accounts));
    let mut disk = Disk::for_account(&ctx, "42").await.unwrap();
    disk.api = Some(srv.uri());
    let profile = disk.profile().await.unwrap();
    assert_eq!(profile.used, 123);
    assert_eq!(profile.total, 456);
    let item: Item = serde_json::from_value(json!({
        "name":"Видео.mov", "type":"file", "path":"disk:/Видео.mov", "file":"https://example.org/temp-signature"
    }))
    .unwrap();
    let link = item.link(&profile.account);
    assert_eq!(link.key, "yandex-account:42");
    assert_eq!(link.base, "disk:/Видео.mov");
    assert_ne!(link.key, item.link(&YandexAccount { uid: "73".into(), login: "bob".into() }).key);
    let saved = serde_json::to_string(&link).unwrap();
    assert!(!saved.contains("test-access") && !saved.contains("temp-signature"));
    ctx.auth = None;
    let provider = super::super::Yandex::default();
    assert!(matches!(provider.list(&ctx, &link).await, Err(Error::NeedAccount(_))));
    let file = RemoteFile { name: item.name, remote: item.path, size: None };
    assert!(matches!(provider.resolve(&ctx, &link, &file).await, Err(Error::NeedAccount(_))));
}

#[tokio::test]
async fn private_pages_tree_and_signed_download() {
    let srv = MockServer::start().await;
    let disk = mock_disk(&srv);
    let folder = "disk:/Папка #1 & 2";
    let sub = format!("{folder}/A");
    let video = format!("{sub}/Клип.mp4");
    for (dir, name, offset, total, children) in [
        (
            folder,
            "Папка #1 & 2",
            "0",
            2,
            json!([{"name":"1.png", "path":format!("{folder}/1.png"), "type":"file", "size":12}]),
        ),
        (folder, "Папка #1 & 2", "1", 2, json!([{"name":"A", "type":"dir", "path":sub}])),
        (
            &sub,
            "A",
            "0",
            1,
            json!([{"name":"Клип.mp4", "type":"file", "path":video, "size":42, "md5":"abc", "sha256":"def"}]),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path("/resources"))
            .and(header("authorization", "OAuth test-access"))
            .and(query_param("path", dir))
            .and(query_param("offset", offset))
            .and(query_param_is_missing("public_key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name":name, "type":"dir", "path":dir, "_embedded":{"items":children, "total":total}
            })))
            .mount(&srv)
            .await;
    }
    let entries = disk.browse(folder).await.unwrap();
    assert_eq!(entries[0].name, "A");
    assert_eq!(entries[1].size, Some(12));
    let ctx = Ctx::new(client());
    let tree = disk.tree(&ctx, folder).await.unwrap();
    let nested = &tree.items[1].children[0];
    assert_eq!(nested.remote, video);
    assert_eq!(nested.md5.as_deref(), Some("abc"));
    assert_eq!(nested.sha256.as_deref(), Some("def"));
    Mock::given(method("GET"))
        .and(path("/resources/download"))
        .and(query_param("path", video.as_str()))
        .and(header("authorization", "OAuth test-access"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"href":"https://downloader.disk.yandex.ru/signed"})),
        )
        .expect(1)
        .mount(&srv)
        .await;
    let direct = disk.download(&video).await.unwrap();
    assert!(direct.headers.is_empty());
    assert_eq!(direct.url, "https://downloader.disk.yandex.ru/signed");
    ctx.cancel.cancel();
    assert!(matches!(disk.tree(&ctx, folder).await, Err(Error::Cancelled)));
}

#[tokio::test]
async fn upload_streams_folder_skips_conflict_and_keeps_oauth_off_transfer_server() {
    let srv = MockServer::start().await;
    let upload = MockServer::start().await;
    let disk = mock_disk(&srv);
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Видеоряд");
    fs::create_dir(&folder).await.unwrap();
    let data = vec![35u8; 820_001];
    fs::write(folder.join("a+b & #.mov"), &data).await.unwrap();
    fs::write(folder.join("conflict.mov"), "old").await.unwrap();
    Mock::given(method("PUT"))
        .and(path("/resources"))
        .and(header("authorization", "OAuth test-access"))
        .and(query_param("path", "disk:/A/Видеоряд"))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&srv)
        .await;
    for (name, status) in [("a+b & #.mov", 200), ("conflict.mov", 409)] {
        Mock::given(method("GET"))
            .and(path("/resources/upload"))
            .and(header("authorization", "OAuth test-access"))
            .and(query_param("path", format!("disk:/A/Видеоряд/{name}")))
            .and(query_param("overwrite", "false"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({"href":format!("{}/put", upload.uri())})))
            .expect(1)
            .mount(&srv)
            .await;
    }
    Mock::given(method("PUT"))
        .and(path("/put"))
        .and(header("content-length", "820001"))
        .and(body_bytes(data))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&upload)
        .await;
    let mut last = 0;
    let result = disk.upload("disk:/A", vec![folder], |_, n, _, _| last = last.max(n)).await;
    assert_eq!((result.files, result.folders, result.errors), (1, 1, 1));
    assert_eq!(last, 820001);
    assert!(result.first_error.unwrap().contains("conflict.mov"));
    assert!(!upload.received_requests().await.unwrap()[0].headers.contains_key(AUTHORIZATION));
}

#[tokio::test]
async fn upload_reports_denied_write_access_without_repeating_the_api_call() {
    let srv = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("Yandex-Disk.txt");
    fs::write(&local, "example").await.unwrap();
    Mock::given(method("GET"))
        .and(path("/resources/upload"))
        .and(query_param("path", "disk:/Yandex-Disk.txt"))
        .and(query_param("overwrite", "false"))
        .and(header("authorization", "OAuth test-access"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": "DiskForbiddenError",
            "message": "OAuth test-access",
            "description": "https://example.org/?signed=secret",
        })))
        .expect(1)
        .mount(&srv)
        .await;
    let report = mock_disk(&srv).upload(ROOT, vec![local.clone(), local], |_, _, _, _| {}).await;
    assert_eq!((report.files, report.errors), (0, 1));
    let message = report.first_error.unwrap();
    assert!(message.contains("403") && message.contains("DiskForbiddenError"));
    assert!(message.contains("не выдал ссылку") && message.contains("cloud_api:disk.write"));
    assert!(!message.contains("test-access") && !message.contains("secret"));
    assert_eq!(srv.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn upload_renews_a_rejected_link_once_and_replays_the_whole_file_without_oauth() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("Yandex-Disk.txt");
    let contents = vec![23u8; 520_001];
    fs::write(&local, &contents).await.unwrap();
    for last_status in [201, 403] {
        let srv = MockServer::start().await;
        let storage = MockServer::start().await;
        for (attempt, status) in [(1, 403), (2, last_status)] {
            let endpoint = format!("/upload/{attempt}");
            Mock::given(method("GET"))
                .and(path("/resources/upload"))
                .and(query_param("path", "disk:/Yandex-Disk.txt"))
                .and(query_param("overwrite", "false"))
                .and(header("authorization", "OAuth test-access"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "href": format!("{}{endpoint}?signed=secret", storage.uri())
                })))
                .with_priority(attempt)
                .up_to_n_times(1)
                .expect(1)
                .mount(&srv)
                .await;
            Mock::given(method("PUT"))
                .and(path(endpoint))
                .and(query_param("signed", "secret"))
                .and(header("content-length", "520001"))
                .and(body_bytes(contents.clone()))
                .respond_with(
                    ResponseTemplate::new(status).set_body_json(json!({"error":"https://example.org/?signed=secret"})),
                )
                .expect(1)
                .mount(&storage)
                .await;
        }
        let report = mock_disk(&srv).upload(ROOT, vec![local.clone()], |_, _, _, _| {}).await;
        if last_status == 201 {
            assert_eq!((report.files, report.errors), (1, 0));
        } else {
            assert_eq!((report.files, report.errors), (0, 1));
            let message = report.first_error.unwrap();
            assert!(message.contains("403") && message.contains("Сервер загрузки"));
            assert!(!message.contains("secret") && !message.contains("cloud_api"));
        }
        assert_eq!(srv.received_requests().await.unwrap().len(), 2);
        let puts = storage.received_requests().await.unwrap();
        assert_eq!(puts.len(), 2);
        assert!(puts.iter().all(|r| !r.headers.contains_key(AUTHORIZATION)));
    }
}

#[tokio::test]
async fn upload_limit_stops_the_batch_and_is_not_misreported_as_missing_permissions() {
    let srv = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("clip.mov");
    fs::write(&local, "example").await.unwrap();
    Mock::given(method("GET"))
        .and(path("/resources/upload"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"href":format!("{}/put", srv.uri())})))
        .expect(1)
        .mount(&srv)
        .await;
    Mock::given(method("PUT"))
        .and(path("/put"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({"error":"DiskUploadTrafficLimitExceeded"})))
        .expect(1)
        .mount(&srv)
        .await;
    let report = mock_disk(&srv).upload(ROOT, vec![local.clone(), local], |_, _, _, _| {}).await;
    let message = report.first_error.unwrap();
    assert!(message.contains("DiskUploadTrafficLimitExceeded") && message.contains("объём загрузок"));
    assert!(!message.contains("cloud_api"));
}

#[tokio::test]
async fn rejects_invalid_paths_and_expired_tokens() {
    let srv = MockServer::start().await;
    let disk = mock_disk(&srv);
    Mock::given(method("GET")).and(path("/")).respond_with(ResponseTemplate::new(401)).mount(&srv).await;
    assert!(matches!(disk.profile().await, Err(Error::NeedAccount(_))));
    assert!(child(ROOT, "..").is_err());
    assert!(child(ROOT, "a/b").is_err());
    assert!(Disk::new(client(), "a\nb").is_err());
    assert!(disk.browse("trash:/").await.is_err());
}

#[tokio::test]
async fn edits_never_overwrite_or_permanently_delete() {
    let srv = MockServer::start().await;
    let disk = mock_disk(&srv);
    let old = "disk:/Дубль #1";
    let dest = "disk:/Кино";
    Mock::given(method("PUT"))
        .and(path("/resources"))
        .and(query_param("path", dest))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&srv)
        .await;
    disk.create_folder(ROOT, " Кино ").await.unwrap();
    for (copy, name, target, status) in
        [(false, "Начало", "/resources/move", 201), (true, "Дубль #1", "/resources/copy", 409)]
    {
        Mock::given(method("POST"))
            .and(path(target))
            .and(header("authorization", "OAuth test-access"))
            .and(query_param("overwrite", "false"))
            .and(query_param("from", old))
            .and(query_param("path", format!("{dest}/{name}")))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&srv)
            .await;
        let result = disk.transfer(old, dest, name, copy).await;
        assert_eq!(result.is_ok(), status == 201);
    }
    Mock::given(method("DELETE"))
        .and(path("/resources"))
        .and(query_param("permanently", "false"))
        .and(query_param("path", old))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&srv)
        .await;
    disk.trash(old).await.unwrap();
    for source in [ROOT, "disk:/Папка/..", "trash:/Тест"] {
        assert!(disk.trash(source).await.is_err());
        assert!(disk.transfer(source, dest, "Имя", false).await.is_err());
    }
    assert!(disk.transfer(old, old, "Внутри", true).await.is_err());
    assert!(disk.create_folder(dest, "a/b").await.is_err());
    assert_eq!(srv.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn asynchronous_edits_poll_only_the_disk_api() {
    let srv = MockServer::start().await;
    let foreign = MockServer::start().await;
    let disk = mock_disk(&srv);
    for (name, url, ok) in [("A", srv.uri(), true), ("B", foreign.uri(), false)] {
        Mock::given(method("DELETE"))
            .and(query_param("path", format!("disk:/{name}")))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({"href":format!("{url}/operations/42")})))
            .mount(&srv)
            .await;
        if ok {
            for (id, status) in ["in-progress", "success"].iter().enumerate() {
                Mock::given(method("GET"))
                    .and(path("/operations/42"))
                    .and(header("authorization", "OAuth test-access"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status":status})))
                    .with_priority(id as u8 + 1)
                    .up_to_n_times(1)
                    .expect(1)
                    .mount(&srv)
                    .await;
            }
        }
        assert_eq!(disk.trash(&format!("disk:/{name}")).await.is_ok(), ok);
    }
    assert!(foreign.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn search_includes_directories_and_nested_files() {
    let srv = MockServer::start().await;
    let disk = mock_disk(&srv);
    for (dir, entries) in [
        (
            "disk:/A",
            json!([{"type":"dir","name":"Съёмка","path":"disk:/A/Съёмка"},{"type":"file","name":"нет","path":"disk:/A/нет"}]),
        ),
        ("disk:/A/Съёмка", json!([{"type":"file","name":"СЪЁМКА.mov","path":"disk:/A/Съёмка/СЪЁМКА.mov"}])),
    ] {
        Mock::given(method("GET"))
            .and(query_param("path", dir))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"path":dir,"name":"A","type":"dir","_embedded":{"items":entries}})),
            )
            .expect(1)
            .mount(&srv)
            .await;
    }
    let mut hits = Vec::new();
    disk.search_in_folders(vec!["disk:/A".into(); 2], " съём ", |n, items| {
        hits.extend(items.into_iter().map(|i| (n, i.name)));
    })
    .await
    .unwrap();
    assert_eq!(hits, [(1, "Съёмка".into()), (2, "СЪЁМКА.mov".into())]);
}

#[tokio::test]
async fn avatar_is_bound_to_account_and_image_host_never_gets_token() {
    let srv = MockServer::start().await;
    let cdn = MockServer::start().await;
    let disk = mock_disk(&srv);
    Mock::given(method("GET"))
        .and(header("authorization", "OAuth test-access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id":"42","default_avatar_id":"123/ab-c"})))
        .mount(&srv)
        .await;
    Mock::given(path("/123/ab-c/islands-75"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"\x89PNG"))
        .expect(1)
        .mount(&cdn)
        .await;
    assert!(disk.fetch_avatar("42", &srv.uri(), &cdn.uri()).await.is_some());
    assert!(disk.fetch_avatar("73", &srv.uri(), &cdn.uri()).await.is_none());
    assert!(!cdn.received_requests().await.unwrap()[0].headers.contains_key(AUTHORIZATION));
}

#[tokio::test]
async fn signed_in_user_still_downloads_public_links_anonymously() {
    let srv = MockServer::start().await;
    let key = "https://disk.yandex.ru/i/FILE";
    let url = "https://downloader.disk.yandex.ru/public";
    for (endpoint, body) in
        [("/public", json!({"name":"Отчёт.pdf", "type":"file","size":42})), ("/public/download", json!({"href":url}))]
    {
        Mock::given(method("GET"))
            .and(path(endpoint))
            .and(query_param("public_key", key))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&srv)
            .await;
    }
    let provider = super::super::Yandex::with_api(format!("{}/public", srv.uri()));
    let mut ctx = Ctx::new(client());
    ctx.auth = Some(Arc::new(Accounts));
    let link = provider.parse(&url::Url::parse(key).unwrap()).unwrap();
    let tree = provider.list(&ctx, &link).await.unwrap();
    let file = RemoteFile { name: tree.name, remote: String::new(), size: Some(42) };
    let direct = provider.resolve(&ctx, &link, &file).await.unwrap();
    assert_eq!(direct.url, url);
    assert!(direct.headers.is_empty());
    for request in srv.received_requests().await.unwrap() {
        assert!(!request.headers.contains_key(AUTHORIZATION));
    }
}

#[tokio::test]
async fn trash_paginates_preserves_unique_paths_and_never_empties_the_bin() {
    let srv = MockServer::start().await;
    let disk = mock_disk(&srv);
    for index in 0..2 {
        let item = json!({"name":"Фильм.mp4","path":format!("trash:/file_{index}"),"type":"file","origin_path":"disk:/Монтаж/Фильм.mp4","deleted":"2026-08-19T00:00:01+00:00"});
        Mock::given(method("GET"))
            .and(path("/trash/resources"))
            .and(query_param("path", TRASH))
            .and(query_param("offset", index.to_string()))
            .and(header("authorization", "OAuth test-access"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"_embedded":{"items":[item],"total":2}})))
            .expect(1)
            .mount(&srv)
            .await;
    }
    let items = disk.trash_contents().await.unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].origin_path.as_deref(), Some("disk:/Монтаж/Фильм.mp4"));
    assert_ne!(items[0].path, items[1].path);
    Mock::given(method("PUT"))
        .and(path("/trash/resources/restore"))
        .and(query_param("path", "trash:/file_0"))
        .and(query_param("overwrite", "false"))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&srv)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/trash/resources"))
        .and(query_param("path", "trash:/file_1"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&srv)
        .await;
    disk.restore(&items[0].path).await.unwrap();
    disk.delete_forever(&items[1].path).await.unwrap();
    for path in [TRASH, ROOT, "", "trash:/..", "trash:/./x", "disk:/video", "trash:/folder/../note"] {
        assert!(disk.restore(path).await.is_err());
        assert!(disk.delete_forever(path).await.is_err());
    }
    assert_eq!(srv.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn publish_only_returns_a_public_link_for_the_requested_item() {
    let srv = MockServer::start().await;
    let disk = mock_disk(&srv);
    let name = "disk:/Съёмка + #1";
    for action in ["publish", "unpublish"] {
        Mock::given(method("PUT"))
            .and(path(format!("/resources/{action}")))
            .and(query_param("path", name))
            .and(header("authorization", "OAuth test-access"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"href":"https://example.org/not-public"})))
            .expect(1)
            .mount(&srv)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/resources"))
        .and(query_param("path", name))
        .and(query_param("fields", "path,public_url"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"path":name,"public_url":"https://disk.yandex.ru/d/public1"})),
        )
        .expect(1)
        .mount(&srv)
        .await;
    assert_eq!(disk.publish(name).await.unwrap(), "https://disk.yandex.ru/d/public1");
    disk.unpublish(name).await.unwrap();
    for forbidden in [ROOT, TRASH, "trash:/old", "disk:/../file"] {
        assert!(disk.publish(forbidden).await.is_err());
        assert!(disk.unpublish(forbidden).await.is_err());
    }
    for invalid in [
        "https://evil.example/file",
        "https://disk.yandex.ru.evil.example/d/id",
        "https://secret@disk.yandex.ru/d/id",
        "file:///etc/file",
        "https://downloader.disk.yandex.ru/d/signed",
    ] {
        let item: Item =
            serde_json::from_value(json!({"name":"test","type":"file","path":name,"public_url":invalid})).unwrap();
        assert!(item.shared_link().is_none());
    }
    assert_eq!(srv.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn thumbnail_uses_only_small_preview_without_sending_oauth_or_getting_download_link() {
    let api = MockServer::start().await;
    let cdn = MockServer::start().await;
    let disk = mock_disk(&api);
    let url = format!("{}/preview", cdn.uri());
    Mock::given(method("GET"))
        .and(path("/resources"))
        .and(query_param("preview_size", "320x200"))
        .and(query_param("preview_crop", "false"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "name":"", "path":ROOT, "type":"dir", "_embedded":{"total":2,"items":[
                {"type":"file","name":"a.mov","path":"disk:/a.mov","preview":url},
                {"type":"file","name":"b.txt","path":"disk:/b.txt"}
            ]}
        })))
        .expect(1)
        .mount(&api)
        .await;
    for (name, len) in [("/preview", 10), ("/huge", 512 * 1024 + 1)] {
        Mock::given(method("GET"))
            .and(path(name))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![42; len]))
            .expect(1)
            .mount(&cdn)
            .await;
    }
    let items = disk.browse(ROOT).await.unwrap();
    assert_eq!(disk.thumbnail(items[0].thumbnail_url().unwrap()).await.unwrap().len(), 10);
    assert_eq!(items[1].thumbnail_url(), None);
    assert!(disk.thumbnail(&format!("{}/huge", cdn.uri())).await.is_err());
    assert!(disk.thumbnail("https://fake.yandex.ru.example.invalid/p").await.is_err());
    assert!(disk.thumbnail("http://preview.yandex.net/insecure").await.is_err());
    assert_eq!(api.received_requests().await.unwrap().len(), 1);
    assert!(cdn.received_requests().await.unwrap().iter().all(|r| !r.headers.contains_key("authorization")));
}

#[tokio::test]
async fn preview_is_private_limits_text_and_never_fetches_the_original_video() {
    let srv = MockServer::start().await;
    let bytes = MockServer::start().await;
    let disk = mock_disk(&srv);
    for (name, preview) in [("disk:/film.mp4", Some(format!("{}/frame", bytes.uri()))), ("disk:/empty.mp4", None)] {
        Mock::given(method("GET"))
            .and(path("/resources"))
            .and(query_param("path", name))
            .and(query_param("preview_crop", "false"))
            .and(header("authorization", "OAuth test-access"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"path":name,"preview":preview})))
            .expect(1)
            .mount(&srv)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/frame"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"frame"))
        .expect(1)
        .mount(&bytes)
        .await;
    Mock::given(method("GET"))
        .and(path("/resources/download"))
        .and(query_param("path", "disk:/note.txt"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"href":format!("{}/content",bytes.uri())})))
        .expect(1)
        .mount(&srv)
        .await;
    Mock::given(method("GET"))
        .and(path("/content"))
        .and(header("range", "bytes=0-65536"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'Z'; 100_000]))
        .expect(1)
        .mount(&bytes)
        .await;
    assert!(matches!(disk.preview("disk:/film.mp4",Some(345_000_000)).await,Ok(Preview::Picture(b)) if b==b"frame"));
    assert!(disk.preview("disk:/empty.mp4", Some(345_000_000)).await.is_err());
    let Ok(Preview::Text(text)) = disk.preview("disk:/note.txt", Some(100_000)).await else { panic!() };
    assert!(text.contains("начало файла") && text.len() < 66_000);
    assert_eq!(srv.received_requests().await.unwrap().len(), 3);
    assert!(bytes.received_requests().await.unwrap().iter().all(|r| !r.headers.contains_key(AUTHORIZATION)));
}

#[tokio::test]
async fn upload_waits_while_paused_and_reports_link_connection_and_completion() {
    let srv = MockServer::start().await;
    let disk = mock_disk(&srv);
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("footage.mp4");
    fs::write(&local, b"video").await.unwrap();
    Mock::given(method("GET"))
        .and(path("/resources/upload"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"href":format!("{}/accept",srv.uri())})))
        .expect(1)
        .mount(&srv)
        .await;
    Mock::given(method("PUT"))
        .and(path("/accept"))
        .and(body_bytes(b"video".to_vec()))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&srv)
        .await;
    let (tx, rx) = tokio::sync::watch::channel(true);
    let handle = tokio::spawn(async move {
        let mut phases = Vec::new();
        let report = disk.upload_controlled(ROOT, vec![local], rx, |_, _, _, _, phase| phases.push(phase)).await;
        (report, phases)
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(srv.received_requests().await.unwrap().is_empty());
    tx.send_replace(false);
    let (report, phases) = handle.await.unwrap();
    assert_eq!((report.files, report.errors), (1, 0));
    assert_eq!(phases.first(), Some(&UploadPhase::Link));
    assert!(phases.contains(&UploadPhase::Connect));
    assert_eq!(phases.last(), Some(&UploadPhase::Complete));
}

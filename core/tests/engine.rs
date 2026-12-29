//! Движок на тестовом HTTP-сервере: докачка, обрывы, 200 вместо 206, HTML, коды ошибок,
//! пауза, снятие галочки, правила конфликта, восстановление после перезапуска.

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use gydm_core::engine::download::CHUNK;
use gydm_core::engine::{Command, Event, StartOpts};
use gydm_core::settings::Settings;
use gydm_core::store::Store;
use gydm_core::tree::JobTree;
use gydm_core::{ConflictMode, FileStatus, JobId, JobState, RemoteNode, Tree};

const LINK: &str = "https://fake.test/folder";

struct Setup {
    server: FileServer,
    provider: Arc<FakeProvider>,
    dir: tempfile::TempDir,
}

async fn setup(items: impl FnOnce(&FileServer) -> Vec<RemoteNode>) -> Setup {
    let server = FileServer::start().await;
    let items = items(&server);
    let provider = Arc::new(FakeProvider {
        tree: Mutex::new(Tree { name: "Съёмка".into(), single_file: false, items, note: None }),
        server: server.clone(),
    });
    Setup { server, provider, dir: tempfile::tempdir().unwrap() }
}

fn settings(dir: &Path) -> Settings {
    Settings { download_dir: dir.to_path_buf(), ..Settings::default() }
}

fn opts(dir: &Path, conflict: ConflictMode) -> StartOpts {
    StartOpts { dest: dir.to_path_buf(), make_sub: true, conflict, now: true, ignore_space: true }
}

async fn open(e: &mut TestEngine) -> (JobId, JobTree) {
    e.send(Command::AddLink { url: LINK.into(), start: None });
    e.wait_for(10, |ev| match ev {
        Event::TreeReady { job, tree } => Some((*job, (**tree).clone())),
        _ => None,
    })
    .await
}

async fn finished(e: &mut TestEngine, secs: u64) -> (bool, usize) {
    e.wait_for(secs, |ev| match ev {
        Event::Finished { ok, failed, .. } => Some((*ok, *failed)),
        _ => None,
    })
    .await
}

fn root(s: &Setup) -> PathBuf {
    s.dir.path().join("Съёмка")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_folder_and_renames_parts() {
    let s = setup(|srv| {
        vec![
            RemoteNode::dir("1 серия", "d1", vec![file("1 серия/a.bin", srv, data(300_000, 1))]),
            file("b.bin", srv, data(1_000_000, 2)),
            file("empty.txt", srv, vec![]),
        ]
    })
    .await;
    // имена в дереве — последняя часть пути
    for n in s.provider.tree.lock().unwrap().items.iter_mut() {
        if n.is_dir {
            n.children[0].name = "a.bin".into();
        }
    }
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, tree) = open(&mut e).await;
    assert_eq!(tree.nodes.len(), 4);
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    assert_eq!(finished(&mut e, 20).await, (true, 0));
    let r = root(&s);
    assert_eq!(std::fs::read(r.join("1 серия/a.bin")).unwrap(), data(300_000, 1));
    assert_eq!(std::fs::read(r.join("b.bin")).unwrap(), data(1_000_000, 2));
    assert_eq!(std::fs::read(r.join("empty.txt")).unwrap().len(), 0);
    assert!(!r.join("b.bin.part").exists());
    assert!(e.log.iter().any(|l| l.starts_with("Готово: 1 серия/a.bin")));
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumes_after_connection_drop() {
    let s = setup(|srv| vec![file("big.bin", srv, data(3_000_000, 3))]).await;
    s.server.behave(|b| {
        b.drop_after = Some(1_000_000);
        b.drop_times = 2;
    });
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    assert_eq!(finished(&mut e, 20).await, (true, 0));
    assert_eq!(std::fs::read(root(&s).join("big.bin")).unwrap(), data(3_000_000, 3));
    let reqs = s.server.requests();
    // первый запрос с нуля, дальше — с того места, где оборвалось
    assert_eq!(reqs[0].1, None);
    assert!(reqs[1].1.unwrap_or(0) > 0, "{reqs:?}");
    assert!(reqs.len() >= 3);
    assert!(e.log.iter().any(|l| l.contains("Нет связи")), "{:?}", e.log);
    assert!(e.log.iter().any(|l| l == "Связь восстановилась."), "{:?}", e.log);
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restarts_from_zero_when_server_ignores_range() {
    let s = setup(|srv| vec![file("f.bin", srv, data(500_000, 4))]).await;
    // .part от «этого же запуска» не обрезается — эмулируем это обрывом
    s.server.behave(|b| {
        b.drop_after = Some(200_000);
        b.drop_times = 1;
        b.ignore_range = true;
    });
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    assert_eq!(finished(&mut e, 20).await, (true, 0));
    assert_eq!(std::fs::read(root(&s).join("f.bin")).unwrap(), data(500_000, 4));
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_part_is_cut_back_to_checkpoint() {
    let size = (2 * CHUNK + 5_000_000) as usize;
    let full = data(size, 5);
    let s = setup(|srv| vec![file("v.mov", srv, full.clone())]).await;
    // .part с прошлого запуска: 2 контрольные точки и хвост, а хвост испорчен
    let r = root(&s);
    std::fs::create_dir_all(&r).unwrap();
    let mut part = full[..(2 * CHUNK + 1_000_000) as usize].to_vec();
    let tail = part.len() - 10;
    part[tail..].fill(0xFF);
    std::fs::write(r.join("v.mov.part"), &part).unwrap();

    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    assert_eq!(finished(&mut e, 60).await, (true, 0));
    // откатились до предпоследней точки: 32 МБ (раньше неё ничего не перекачивали)
    let starts: Vec<u64> = s.server.requests().iter().map(|r| r.1.unwrap_or(0)).collect();
    assert_eq!(starts.iter().min(), Some(&CHUNK), "{starts:?}");
    assert!(std::fs::read(r.join("v.mov")).unwrap() == full);
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn html_instead_of_file_is_a_limit_error() {
    let s = setup(|srv| vec![file("f.bin", srv, data(10_000, 6)), file("g.bin", srv, data(10_000, 7))]).await;
    s.server.behave(|b| b.html = true);
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    let mut last = None;
    let summary = e
        .wait_for(20, |ev| match ev {
            Event::Job(s) if s.id == job => {
                last = Some(s.clone());
                None
            }
            Event::Finished { ok: false, failed: 2, .. } => last.clone(),
            _ => None,
        })
        .await;
    assert_eq!(summary.state, JobState::Error);
    assert!(summary.retry_at.is_some());
    // HTML в файл не записан
    assert!(!root(&s).join("f.bin").exists());
    let html_len = std::fs::metadata(root(&s).join("f.bin.part")).map(|m| m.len()).unwrap_or(0);
    assert_eq!(html_len, 0);

    // лимит прошёл — «Повторить»
    s.server.behave(|b| b.html = false);
    e.send(Command::Retry { job, node: None });
    assert_eq!(finished(&mut e, 20).await, (true, 0));
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_length_fails_after_limit_others_continue() {
    let s = setup(|srv| vec![file("a.bin", srv, data(10_000, 8)), file("b.bin", srv, data(20_000, 9))]).await;
    s.server.behave(|b| b.wrong_length = true);
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    assert_eq!(finished(&mut e, 20).await, (false, 2));
    assert!(e.log.iter().any(|l| l.starts_with("Сбой на a.bin: Сервер отдаёт")), "{:?}", e.log);
    assert!(e.log.iter().any(|l| l.starts_with("НЕ СКАЧАЛСЯ: a.bin")));
    // fail_limit = 3 попытки на файл
    assert_eq!(s.server.requests().iter().filter(|r| r.0 == "a.bin").count(), 3);
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forbidden_then_ok_retries_with_fresh_link() {
    let s = setup(|srv| vec![file("a.bin", srv, data(50_000, 10))]).await;
    s.server.behave(|b| b.status = Some((403, 2)));
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    assert_eq!(finished(&mut e, 20).await, (true, 0));
    assert_eq!(s.server.requests().len(), 3);
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_keeps_bytes_and_resume_continues() {
    let s = setup(|srv| vec![file("slow.bin", srv, data(4_000_000, 11))]).await;
    s.server.behave(|b| b.slow = Some(Duration::from_millis(20)));
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    e.wait_for(20, |ev| match ev {
        Event::Progress { done, .. } if *done > 1_000_000 => Some(()),
        _ => None,
    })
    .await;
    e.send(Command::Pause { job });
    e.wait_for(10, |ev| match ev {
        Event::Files { files, .. } if files.iter().any(|f| f.status == FileStatus::Queued && f.done > 0) => Some(()),
        _ => None,
    })
    .await;
    let part = std::fs::metadata(root(&s).join("slow.bin.part")).unwrap().len();
    assert!(part > 1_000_000);
    s.server.behave(|b| b.slow = None);
    e.send(Command::Resume { job });
    assert_eq!(finished(&mut e, 20).await, (true, 0));
    let reqs = s.server.requests();
    // после паузы — докачка в том же запуске, без отката
    assert_eq!(reqs.last().unwrap().1, Some(part), "{reqs:?}");
    assert_eq!(std::fs::read(root(&s).join("slow.bin")).unwrap(), data(4_000_000, 11));
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unchecking_during_download_stops_file() {
    let s = setup(|srv| vec![file("a.bin", srv, data(3_000_000, 12)), file("b.bin", srv, data(10_000, 13))]).await;
    s.server.behave(|b| b.slow = Some(Duration::from_millis(30)));
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, tree) = open(&mut e).await;
    let a = tree.nodes.iter().find(|n| n.name == "a.bin").unwrap().id;
    let b = tree.nodes.iter().find(|n| n.name == "b.bin").unwrap().id;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    e.wait_for(20, |ev| match ev {
        Event::Progress { active, .. } if active.iter().any(|(id, d)| *id == a && *d > 100_000) => Some(()),
        _ => None,
    })
    .await;
    e.send(Command::SetSelection { job, selected: vec![b] });
    assert_eq!(finished(&mut e, 20).await, (true, 0));
    assert!(!root(&s).join("a.bin").exists());
    assert!(root(&s).join("b.bin").exists());
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conflict_modes() {
    let s = setup(|srv| {
        vec![
            file("same.bin", srv, data(1000, 14)),
            file("short.bin", srv, data(2000, 15)),
            file("long.bin", srv, data(500, 16)),
        ]
    })
    .await;
    let r = root(&s);
    std::fs::create_dir_all(&r).unwrap();
    let prepare = || {
        std::fs::write(r.join("same.bin"), data(1000, 14)).unwrap();
        std::fs::write(r.join("short.bin"), &data(2000, 15)[..700]).unwrap();
        std::fs::write(r.join("long.bin"), data(900, 99)).unwrap();
    };

    // Докачать: тот же размер — готово, меньше — докачать, больше — заново
    prepare();
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    assert_eq!(finished(&mut e, 20).await, (true, 0));
    assert_eq!(std::fs::read(r.join("short.bin")).unwrap(), data(2000, 15));
    assert_eq!(std::fs::read(r.join("long.bin")).unwrap(), data(500, 16));
    let reqs = s.server.requests();
    assert!(!reqs.iter().any(|q| q.0 == "same.bin"));
    // .part с прошлого запуска меньше 64 МБ откатывается к нулю
    assert!(reqs.iter().any(|q| q.0 == "short.bin" && q.1.is_none()));
    e.shutdown().await;

    // Пропустить: ничего не качаем
    prepare();
    s.server.state.lock().unwrap().requests.clear();
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Skip) });
    assert_eq!(finished(&mut e, 20).await, (true, 0));
    assert!(s.server.requests().is_empty());
    assert_eq!(std::fs::read(r.join("long.bin")).unwrap(), data(900, 99));
    e.shutdown().await;

    // Заменить: качаем всё заново
    prepare();
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Replace) });
    assert_eq!(finished(&mut e, 20).await, (true, 0));
    let reqs = s.server.requests();
    assert_eq!(reqs.len(), 3);
    assert!(reqs.iter().all(|q| q.1.is_none()));
    assert_eq!(std::fs::read(r.join("long.bin")).unwrap(), data(500, 16));
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn md5_mismatch_redownloads() {
    let s = setup(|srv| {
        let mut n = file("a.bin", srv, data(10_000, 17));
        n.md5 = Some("00000000000000000000000000000000".into());
        vec![n]
    })
    .await;
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    assert_eq!(finished(&mut e, 20).await, (false, 1));
    assert!(e.log.iter().any(|l| l.contains("Контрольная сумма не совпала")));
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_files() {
    let s = setup(|srv| (0..6).map(|i| file(&format!("{i}.bin"), srv, data(200_000, i as u8))).collect()).await;
    s.server.behave(|b| b.slow = Some(Duration::from_millis(10)));
    let mut st = settings(s.dir.path());
    st.files_at_once = 3;
    let mut e = TestEngine::start(s.provider.clone(), None, st);
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    let max_active = Arc::new(Mutex::new(0usize));
    let m = max_active.clone();
    e.wait_for(20, move |ev| match ev {
        Event::Progress { active, .. } => {
            let mut g = m.lock().unwrap();
            *g = (*g).max(active.len());
            None
        }
        Event::Finished { ok, .. } => Some(*ok),
        _ => None,
    })
    .await;
    assert_eq!(*max_active.lock().unwrap(), 3);
    for i in 0..6u8 {
        assert_eq!(std::fs::read(root(&s).join(format!("{i}.bin"))).unwrap(), data(200_000, i));
    }
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn survives_restart_and_continues() {
    let s = setup(|srv| vec![file("a.bin", srv, data(200_000, 20)), file("b.bin", srv, data(3_000_000, 21))]).await;
    s.server.behave(|b| b.slow = Some(Duration::from_millis(20)));
    let db = s.dir.path().join("state.db");
    let dl = s.dir.path().join("dl");

    let mut e = TestEngine::start(s.provider.clone(), Some(Store::open(&db).unwrap()), settings(&dl));
    let (job, tree) = open(&mut e).await;
    let a = tree.nodes.iter().find(|n| n.name == "a.bin").unwrap().id;
    // снимаем галочку с a.bin — после перезапуска она должна остаться снятой
    let b = tree.nodes.iter().find(|n| n.name == "b.bin").unwrap().id;
    e.send(Command::SetSelection { job, selected: vec![b] });
    e.send(Command::Start { job, opts: opts(&dl, ConflictMode::Resume) });
    e.wait_for(20, |ev| match ev {
        Event::Progress { done, .. } if *done > 500_000 => Some(()),
        _ => None,
    })
    .await;
    // «убили» приложение посреди скачивания
    e.join.abort();
    drop(e.events);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(dl.join("Съёмка/b.bin.part").exists());

    s.server.behave(|b| b.slow = None);
    let mut e = TestEngine::start(s.provider.clone(), Some(Store::open(&db).unwrap()), settings(&dl));
    assert_eq!(finished(&mut e, 30).await, (true, 0));
    assert_eq!(std::fs::read(dl.join("Съёмка/b.bin")).unwrap(), data(3_000_000, 21));
    assert!(!dl.join("Съёмка/a.bin").exists());
    let loaded = Store::open(&db).unwrap().load_jobs().unwrap();
    let t = loaded[0].1.as_ref().unwrap();
    assert!(!t.get(a).unwrap().selected);
    assert_eq!(t.get(b).unwrap().status, FileStatus::Done);
    assert_eq!(loaded[0].0.state, JobState::Done);
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_with_files_removes_them() {
    let s = setup(|srv| vec![RemoteNode::dir("d", "d", vec![file("d/a.bin", srv, data(5000, 22))])]).await;
    for n in s.provider.tree.lock().unwrap().items.iter_mut() {
        n.children[0].name = "a.bin".into();
    }
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    assert_eq!(finished(&mut e, 20).await, (true, 0));
    assert!(root(&s).join("d/a.bin").exists());
    e.send(Command::Cancel { job, with_files: true });
    e.wait_for(5, |ev| matches!(ev, Event::JobRemoved(_)).then_some(())).await;
    for _ in 0..50 {
        if !root(&s).exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!root(&s).exists());
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bad_link_and_low_space() {
    let s = setup(|srv| vec![file("a.bin", srv, data(5000, 23))]).await;
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    e.send(Command::AddLink { url: "https://example.com/x".into(), start: None });
    e.wait_for(5, |ev| matches!(ev, Event::BadLink { .. }).then_some(())).await;

    // огромный файл — места не хватит
    s.provider.tree.lock().unwrap().items[0].size = Some(u64::MAX / 4);
    let (job, _) = open(&mut e).await;
    let mut o = opts(s.dir.path(), ConflictMode::Resume);
    o.ignore_space = false;
    e.send(Command::Start { job, opts: o });
    let (free, need) = e
        .wait_for(5, |ev| match ev {
            Event::LowSpace { free, need, .. } => Some((*free, *need)),
            _ => None,
        })
        .await;
    assert!(free < need);
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reading_job_is_read_again_after_restart() {
    let s = setup(|srv| vec![file("a.bin", srv, data(1000, 30))]).await;
    let db = s.dir.path().join("state.db");
    {
        // загрузка «застряла» на чтении ссылки: закрыли окно в этот момент
        let store = Store::open(&db).unwrap();
        let meta = gydm_core::engine::JobMeta {
            id: 0,
            link: gydm_core::LinkRef {
                provider: gydm_core::ProviderId::Yandex,
                url: LINK.into(),
                key: "/folder".into(),
                base: String::new(),
                kind: gydm_core::LinkKind::Unknown,
            },
            name: "folder".into(),
            dest: s.dir.path().to_path_buf(),
            make_sub: true,
            conflict: ConflictMode::Resume,
            state: JobState::Reading,
            position: 0,
            created: chrono::Local::now(),
            finished: None,
            error: None,
            retry_at: None,
            spent_secs: 0,
        };
        store.insert_job(&meta).unwrap();
    }
    let mut e = TestEngine::start(s.provider.clone(), Some(Store::open(&db).unwrap()), settings(s.dir.path()));
    let state = e
        .wait_for(10, |ev| match ev {
            Event::Job(j) if j.state == JobState::Picking => Some(j.state),
            _ => None,
        })
        .await;
    assert_eq!(state, JobState::Picking);
    e.shutdown().await;
}

// ---------------- несколько потоков на файл ----------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_file_in_several_threads() {
    let size = 12_000_000;
    let s = setup(|srv| vec![file("big.bin", srv, data(size, 40))]).await;
    s.server.behave(|b| b.slow = Some(Duration::from_millis(2)));
    let mut st = settings(s.dir.path());
    st.threads_per_file = 4;
    let mut e = TestEngine::start(s.provider.clone(), None, st);
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    assert_eq!(finished(&mut e, 60).await, (true, 0));
    assert!(std::fs::read(root(&s).join("big.bin")).unwrap() == data(size, 40));
    assert!(!root(&s).join("big.bin.part").exists());
    assert!(
        !root(&s).join("big.bin.part.map").exists(),
        "{:?} {:?}",
        e.log,
        std::fs::read_dir(root(&s)).unwrap().map(|d| d.unwrap().file_name()).collect::<Vec<_>>()
    );
    let reqs = s.server.requests();
    assert!(reqs.iter().filter(|r| r.1.is_some()).count() >= 4, "{reqs:?}");
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn several_threads_fall_back_when_server_ignores_range() {
    let size = 6_000_000;
    let s = setup(|srv| vec![file("big.bin", srv, data(size, 41))]).await;
    s.server.behave(|b| b.ignore_range = true);
    let mut st = settings(s.dir.path());
    st.threads_per_file = 4;
    let mut e = TestEngine::start(s.provider.clone(), None, st);
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    assert_eq!(finished(&mut e, 60).await, (true, 0));
    assert!(std::fs::read(root(&s).join("big.bin")).unwrap() == data(size, 41));
    assert!(e.log.iter().any(|l| l.contains("одним потоком")), "{:?}", e.log);
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn threads_change_while_downloading() {
    let size = 10_000_000;
    let s = setup(|srv| vec![file("big.bin", srv, data(size, 42))]).await;
    s.server.behave(|b| b.slow = Some(Duration::from_millis(15)));
    let mut st = settings(s.dir.path());
    st.threads_per_file = 1;
    let mut e = TestEngine::start(s.provider.clone(), None, st.clone());
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    e.wait_for(20, |ev| match ev {
        Event::Progress { done, .. } if *done > 500_000 => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(s.server.requests().len(), 1);
    // прямо во время скачивания: 6 потоков
    st.threads_per_file = 6;
    e.send(Command::SetSettings(Box::new(st)));
    assert_eq!(finished(&mut e, 60).await, (true, 0));
    assert!(std::fs::read(root(&s).join("big.bin")).unwrap() == data(size, 42));
    let reqs = s.server.requests();
    assert!(reqs.len() >= 6, "{reqs:?}");
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn several_threads_survive_drops() {
    let size = 9_000_000;
    let s = setup(|srv| vec![file("big.bin", srv, data(size, 43))]).await;
    s.server.behave(|b| {
        b.drop_after = Some(700_000);
        b.drop_times = 5;
    });
    let mut st = settings(s.dir.path());
    st.threads_per_file = 3;
    let mut e = TestEngine::start(s.provider.clone(), None, st);
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    assert_eq!(finished(&mut e, 60).await, (true, 0));
    assert!(std::fs::read(root(&s).join("big.bin")).unwrap() == data(size, 43));
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fewer_files_at_once_on_the_fly() {
    let s = setup(|srv| (0..4).map(|i| file(&format!("{i}.bin"), srv, data(400_000, 50 + i as u8))).collect()).await;
    s.server.behave(|b| b.slow = Some(Duration::from_millis(20)));
    let mut st = settings(s.dir.path());
    st.files_at_once = 3;
    let mut e = TestEngine::start(s.provider.clone(), None, st.clone());
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    e.wait_for(20, |ev| match ev {
        Event::Progress { active, .. } if active.len() == 3 => Some(()),
        _ => None,
    })
    .await;
    st.files_at_once = 1;
    e.send(Command::SetSettings(Box::new(st)));
    // через пару тиков качается только один файл
    let mut seen_one = false;
    let ok = e
        .wait_for(30, |ev| match ev {
            Event::Progress { active, .. } if active.len() == 1 => {
                seen_one = true;
                None
            }
            Event::Progress { active, .. } if seen_one && active.len() > 1 => Some(false),
            Event::Finished { ok, .. } => Some(*ok),
            _ => None,
        })
        .await;
    assert!(ok && seen_one);
    for i in 0..4u8 {
        assert_eq!(std::fs::read(root(&s).join(format!("{i}.bin"))).unwrap(), data(400_000, 50 + i));
    }
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spent_time_is_counted() {
    // ~2,8 с скачивания: запас, чтобы на загруженной машине не выйти меньше секунды
    let s = setup(|srv| vec![file("a.bin", srv, data(400_000, 60))]).await;
    s.server.behave(|b| b.slow = Some(Duration::from_millis(400)));
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    let spent = e
        .wait_for(30, |ev| match ev {
            Event::Job(j) if j.state == JobState::Done => Some(j.spent_secs),
            _ => None,
        })
        .await;
    assert!(spent >= 1, "{spent}");
    e.shutdown().await;
}
async fn scenario(mode: ConflictMode, extra_part: bool, delete: bool, bad_server: bool) {
    let s = setup(|srv| {
        let mut f = file("x", srv, b"abc".to_vec());
        f.md5 = Some("900150983cd24fb0d6963f7d28e17f72".into());
        vec![f]
    })
    .await;
    std::fs::create_dir_all(root(&s)).unwrap();
    let p = root(&s).join("x");
    std::fs::write(&p, if extra_part { "abcd" } else { "xxx" }).unwrap();
    if extra_part {
        std::fs::write(root(&s).join("x.part"), "a").unwrap();
    }
    if bad_server {
        s.server.behave(|b| b.html = true);
    }
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), mode) });
    assert_eq!(finished(&mut e, 10).await.0, !bad_server);
    if delete {
        e.send(Command::Cancel { job, with_files: true });
        e.wait_for(5, |ev| matches!(ev,Event::FilesRemoved(id) if *id==job).then_some(())).await;
    }
    e.shutdown().await;
    let expected = if extra_part {
        "abcd"
    } else if mode == ConflictMode::Resume {
        "abc"
    } else {
        "xxx"
    };
    assert_eq!(std::fs::read_to_string(p).ok().as_deref(), Some(expected));
}
#[tokio::test]
async fn delete_skipped() {
    scenario(ConflictMode::Skip, false, true, false).await
}
#[tokio::test]
async fn skip_with_part() {
    scenario(ConflictMode::Skip, true, false, false).await
}
#[tokio::test]
async fn same_size_hash() {
    scenario(ConflictMode::Resume, false, false, false).await
}
#[tokio::test]
async fn failed_replace() {
    scenario(ConflictMode::Replace, false, false, true).await
}
#[tokio::test]
async fn invalid_zip() {
    let s = setup(|srv| {
        let mut f = file("x.zip", srv, b"abc".to_vec());
        f.unpack = true;
        vec![f]
    })
    .await;
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    assert!(!finished(&mut e, 10).await.0);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_range_map() {
    let size = (CHUNK * 2) as usize;
    let s = setup(|srv| vec![file("x", srv, vec![42; size])]).await;
    std::fs::create_dir_all(root(&s)).unwrap();
    std::fs::File::create(root(&s).join("x.part")).unwrap().set_len(size as u64).unwrap();
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    assert!(finished(&mut e, 30).await.0);
    e.shutdown().await;
    assert!(std::fs::read(root(&s).join("x")).unwrap().iter().all(|&b| b == 42));
}
#[tokio::test]
async fn replace_again() {
    let s = setup(|srv| vec![file("x", srv, b"abc".to_vec())]).await;
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    for bytes in [b"abc", b"xyz"] {
        s.server.add("x", bytes.to_vec());
        let (job, _) = open(&mut e).await;
        e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Replace) });
        assert!(finished(&mut e, 10).await.0);
        assert_eq!(std::fs::read(root(&s).join("x")).unwrap(), bytes);
    }
    e.shutdown().await;
}

#[tokio::test]
async fn delete_after_restart_keeps_modified_and_preexisting_files() {
    let s = setup(|srv| vec![file("new", srv, vec![1]), file("edited", srv, vec![2]), file("old", srv, vec![3])]).await;
    let r = root(&s);
    std::fs::create_dir_all(&r).unwrap();
    std::fs::write(r.join("old"), [4]).unwrap();
    let db = s.dir.path().join("queue.db");
    let start = || TestEngine::start(s.provider.clone(), Some(Store::open(&db).unwrap()), settings(s.dir.path()));
    let mut e = start();
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    assert!(finished(&mut e, 10).await.0);
    e.shutdown().await;
    std::fs::write(r.join("edited"), [5, 6]).unwrap();
    let mut e = start();
    e.send(Command::Cancel { job, with_files: true });
    e.wait_for(5, |ev| matches!(ev,Event::FilesRemoved(id) if *id==job).then_some(())).await;
    assert!(!r.join("new").exists());
    assert_eq!(std::fs::read(r.join("edited")).unwrap(), [5, 6]);
    assert_eq!(std::fs::read(r.join("old")).unwrap(), [4]);
    e.shutdown().await;
}

#[tokio::test]
async fn zip_conflict_keeps_archive_and_retries_without_network() {
    use std::io::{Cursor, Write};
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file("file", zip::write::SimpleFileOptions::default()).unwrap();
    zip.write_all(b"new").unwrap();
    let bytes = zip.finish().unwrap().into_inner();
    let s = setup(|srv| {
        let mut f = file("data.zip", srv, bytes);
        f.unpack = true;
        vec![f]
    })
    .await;
    let r = root(&s);
    std::fs::create_dir_all(r.join("data")).unwrap();
    std::fs::write(r.join("data/file"), "old").unwrap();
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Replace) });
    assert_eq!(finished(&mut e, 10).await, (false, 1));
    assert_eq!(std::fs::read(r.join("data/file")).unwrap(), b"old");
    assert!(r.join("data.zip").is_file());
    std::fs::rename(r.join("data"), r.join("backup")).unwrap();
    e.send(Command::Retry { job, node: None });
    assert_eq!(finished(&mut e, 10).await, (true, 0));
    assert_eq!(std::fs::read(r.join("data/file")).unwrap(), b"new");
    assert_eq!(s.server.requests().len(), 1);
    e.shutdown().await;
}

#[tokio::test]
async fn update_digest_checked_before_publish() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let srv = MockServer::start().await;
    Mock::given(method("GET")).respond_with(ResponseTemplate::new(200).set_body_string("abc")).mount(&srv).await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("update.zip");
    let http = reqwest::Client::new();
    let url = srv.uri();
    let get = |digest| gydm_core::update::download(&http, &url, &dest, digest, |_, _| {});
    assert!(get("sha256:wrong").await.is_err());
    assert!(!dest.exists());
    get("sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad").await.unwrap();
    assert_eq!(std::fs::read(dest).unwrap(), b"abc");
}

#[tokio::test]
async fn refresh_completed_folder_waits_for_resume_and_downloads_only_new_files() {
    let s = setup(|srv| vec![file("old.bin", srv, vec![1])]).await;
    let mut e = TestEngine::start(s.provider.clone(), None, settings(s.dir.path()));
    let (job, _) = open(&mut e).await;
    e.send(Command::Start { job, opts: opts(s.dir.path(), ConflictMode::Resume) });
    assert_eq!(finished(&mut e, 10).await, (true, 0));

    // При неизменном списке папка остаётся в разделе «Готово».
    e.send(Command::Refresh { job });
    let unchanged = after_refresh(&mut e, job).await;
    assert_eq!(unchanged.state, JobState::Done);
    assert!(unchanged.finished.is_some());

    // Новый файл сортируется перед старым и меняет его NodeId.
    s.provider.tree.lock().unwrap().items.push(file("new.bin", &s.server, vec![2]));
    e.send(Command::Refresh { job });
    let updated = after_refresh(&mut e, job).await;
    assert_eq!(updated.state, JobState::Paused);
    assert!(updated.finished.is_none());
    assert_eq!((updated.files_done, updated.files), (1, 2));
    assert_eq!(s.server.requests().len(), 1);
    e.send(Command::Resume { job });
    assert_eq!(finished(&mut e, 10).await, (true, 0));
    assert_eq!(std::fs::read(root(&s).join("new.bin")).unwrap(), [2]);
    assert_eq!(std::fs::read(root(&s).join("old.bin")).unwrap(), [1]);
    assert_eq!(s.server.requests(), vec![("old.bin".into(), None), ("new.bin".into(), None)]);
    e.shutdown().await;
}

async fn after_refresh(e: &mut TestEngine, job: JobId) -> gydm_core::engine::JobSummary {
    e.wait_for(10, |ev| matches!(ev, Event::TreeReady {job:id, ..} if *id == job).then_some(())).await;
    e.wait_for(10, |ev| match ev {
        Event::Job(s) if s.id == job => Some(s.clone()),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn restores_completed_folder_with_queued_files_from_old_version() {
    let s = setup(|srv| vec![file("new.bin", srv, vec![2])]).await;
    let db = s.dir.path().join("queue.db");
    let start = || TestEngine::start(s.provider.clone(), Some(Store::open(&db).unwrap()), settings(s.dir.path()));
    let mut e = start();
    let (job, _) = open(&mut e).await;
    e.shutdown().await;
    {
        let store = Store::open(&db).unwrap();
        let (mut meta, tree) = store.load_jobs().unwrap().pop().unwrap();
        meta.state = JobState::Done;
        meta.finished = Some(chrono::Local::now());
        meta.dest = s.dir.path().to_owned();
        meta.make_sub = true;
        store.save_snapshot(&meta, &tree.unwrap()).unwrap();
    }
    let mut e = start();
    let restored = e
        .wait_for(10, |ev| match ev {
            Event::Job(s) if s.id == job => Some(s.clone()),
            _ => None,
        })
        .await;
    assert_eq!(restored.state, JobState::Paused);
    assert!(restored.finished.is_none());
    assert!(s.server.requests().is_empty());
    e.send(Command::Resume { job });
    assert_eq!(finished(&mut e, 10).await, (true, 0));
    assert_eq!(std::fs::read(root(&s).join("new.bin")).unwrap(), [2]);
    e.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_resource_enters_queue_and_preserves_owner_and_path() {
    let s = setup(|srv| vec![file("a.bin", srv, data(8192, 7)), file("b.bin", srv, data(1024, 9))]).await;
    let db = s.dir.path().join("state.db");
    std::fs::create_dir_all(root(&s)).unwrap();
    std::fs::write(root(&s).join("b.bin"), b"local").unwrap();
    let mut e = TestEngine::start(s.provider.clone(), Some(Store::open(&db).unwrap()), settings(s.dir.path()));
    let link = gydm_core::LinkRef {
        provider: gydm_core::ProviderId::Yandex,
        url: "Яндекс Диск · alex · disk:/Съёмка".into(),
        key: "yandex-account:42".into(),
        base: "disk:/Съёмка".into(),
        kind: gydm_core::LinkKind::Folder,
    };
    e.send(Command::AddResource { link: link.clone(), start: opts(s.dir.path(), ConflictMode::Skip) });
    assert_eq!(finished(&mut e, 10).await, (true, 0));
    e.shutdown().await;
    let jobs = Store::open(&db).unwrap().load_jobs().unwrap();
    assert_eq!(jobs[0].0.link, link);
    assert_eq!(std::fs::read(root(&s).join("a.bin")).unwrap(), data(8192, 7));
    assert_eq!(std::fs::read(root(&s).join("b.bin")).unwrap(), b"local");
}

//! Приложение: окно Slint поверх движка gydm-core.

slint::include_modules!();

pub mod accounts;
pub mod controller;
pub mod platform;
pub mod taskbar;
pub mod tray;
pub mod view;

use std::sync::Arc;
use std::time::Duration;

use gydm_core::Provider;
use gydm_core::engine::{Command, EngineBuilder};
use gydm_core::settings::{Paths, Settings};
use gydm_core::store::Store;
use slint::ComponentHandle;

use crate::accounts::Accounts;
use crate::controller::{Controller, ExitAction};

pub struct RunOptions {
    pub providers: Vec<Arc<dyn Provider>>,
    pub paths: Paths,
    /// Ещё что-то сделать после запуска (демо, проверки).
    #[allow(clippy::type_complexity)]
    pub after_start: Option<Box<dyn FnOnce(&MainWindow, gydm_core::engine::EngineHandle, &tokio::runtime::Handle)>>,
}

impl Default for RunOptions {
    fn default() -> Self {
        RunOptions { providers: gydm_providers::all(), paths: Paths::default_location(), after_start: None }
    }
}

fn init_logging(paths: &Paths) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::prelude::*;
    let _ = std::fs::create_dir_all(&paths.logs);
    let file = tracing_appender::rolling::daily(&paths.logs, "gydm.log");
    let (nb, guard) = tracing_appender::non_blocking(file);
    let filter = tracing_subscriber::EnvFilter::try_from_env("GYDM_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,gydm=debug,gydm_core=debug,gydm_providers=debug"));
    let reg = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_ansi(false).with_writer(nb));
    if cfg!(debug_assertions) {
        let _ = reg.with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr)).try_init();
    } else {
        let _ = reg.try_init();
    }
    Some(guard)
}

pub fn run(opts: RunOptions) -> Result<(), slint::PlatformError> {
    let paths = opts.paths;
    let _log_guard = init_logging(&paths);
    tracing::info!("запуск GYDM {}; данные: {}", env!("CARGO_PKG_VERSION"), paths.dir.display());
    let autostarted = std::env::args().any(|a| a == "--autostart");
    // вторую копию не запускаем: просим первую показать окно
    #[cfg(not(windows))]
    let _instance_lock = {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(paths.dir.join("instance.lock"))
            .map_err(|e| slint::PlatformError::from(e.to_string()))?;
        match file.try_lock() {
            Ok(()) => file,
            Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
            Err(e) => return Err(e.to_string().into()),
        }
    };
    let show_requested = match tray::single_instance(&paths.dir) {
        tray::Instance::First(flag) => flag,
        tray::Instance::Other => {
            tracing::info!("GYDM уже запущен — показываю его окно");
            return Ok(());
        }
    };
    if let Ok(exe) = std::env::current_exe() {
        // после обновления переносимой версии остался старый .exe
        gydm_core::update::cleanup(&exe);
    }
    #[cfg(windows)]
    let _ = std::fs::remove_dir_all(paths.dir.join("updates"));

    let settings = Settings::load(&paths.settings);
    if !paths.settings.exists() {
        let _ = settings.save(&paths.settings);
    }
    platform::register_app(&paths.dir);
    if settings.autostart {
        // программу могли перенести — обновляем путь в автозапуске
        if let Err(e) = platform::set_autostart(true) {
            tracing::warn!("автозапуск не обновился: {e}");
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_name("gydm-net")
        .enable_all()
        .build()
        .expect("рантайм tokio");
    let http = gydm_core::http::client(&settings);
    let accounts = Arc::new(Accounts::new(http.clone(), &settings));

    let store = match Store::open(&paths.db) {
        Ok(s) => Some(s),
        Err(e) => {
            tracing::error!("база {} не открылась: {e}; работаю без сохранения очереди", paths.db.display());
            None
        }
    };
    let providers = opts.providers;
    let (engine, mut events, join) = rt.block_on(async {
        let mut b = EngineBuilder::new(providers.clone()).settings(settings.clone()).http(http).auth(accounts.clone());
        if let Some(s) = store {
            b = b.store(s);
        }
        b.spawn()
    });

    let ui = MainWindow::new()?;
    ui.set_font(platform::ui_font().into());
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    if cfg!(target_os = "macos") {
        ui.set_paste_shortcut("⌘V".into());
    }
    ui.set_sidebar_width(settings.sidebar_width as f32);
    ui.on_open_github(|| {
        platform::open_url(&format!("https://github.com/{}", gydm_core::update::REPO));
    });
    let ctl = Controller::new(&ui, engine.clone(), providers, paths, settings, rt.handle().clone(), accounts);

    wire(&ui, &ctl);

    let mut tray = tray::Tray::new();
    ctl.borrow_mut().tray_available = tray.is_some();
    // запустили вместе с Windows: сразу в трей, а без трея — свёрнутым
    let start_hidden = autostarted && tray.is_some() && ctl.borrow().settings.close_to_tray;

    // события движка, трея и повторного запуска — каждые 100 мс
    let timer = slint::Timer::default();
    {
        let ctl = ctl.clone();
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
            let mut c = ctl.borrow_mut();
            c.pump(&mut events);
            if show_requested.swap(false, std::sync::atomic::Ordering::SeqCst) {
                c.show_window();
            }
            if let Some(t) = tray.as_mut() {
                for a in t.poll() {
                    c.tray_action(a);
                }
                t.update(c.tray_state());
            }
        });
    }

    // ссылка из буфера при запуске
    {
        let ctl = ctl.clone();
        slint::Timer::single_shot(Duration::from_millis(700), move || {
            let mut c = ctl.borrow_mut();
            if c.settings.use_clipboard && c.row_count() == 0 && c.is_empty_view() {
                c.new_download_if_clipboard();
            }
        });
    }

    if autostarted && !start_hidden {
        let w = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(50), move || {
            if let Some(ui) = w.upgrade() {
                ui.window().set_minimized(true);
            }
        });
    }

    // обновления — при каждом запуске
    if ctl.borrow().settings.update_check && std::env::var("GYDM_SMOKE").is_err() {
        let ctl = ctl.clone();
        slint::Timer::single_shot(Duration::from_millis(1500), move || {
            ctl.borrow_mut().check_update(false);
        });
    }

    if let Some(f) = opts.after_start {
        f(&ui, engine.clone(), rt.handle());
    }

    // проверка запуска в CI: открыть окно, подождать и закрыться самому
    if let Some(secs) = std::env::var("GYDM_SMOKE").ok().and_then(|s| s.parse::<u64>().ok()) {
        tracing::info!("проверка запуска: закроюсь через {secs} с");
        slint::Timer::single_shot(Duration::from_secs(secs), || {
            tracing::info!("проверка запуска: окно открылось, закрываюсь");
            let _ = slint::quit_event_loop();
        });
    }

    // окно может прятаться в трей, поэтому цикл событий идёт до явного выхода
    if !start_hidden {
        ui.show()?;
    }
    slint::run_event_loop_until_quit()?;

    tracing::info!("закрываю: останавливаю скачивание, недокачанное продолжится при следующем запуске");
    engine.send(Command::Shutdown);
    rt.block_on(async {
        let _ = tokio::time::timeout(Duration::from_secs(8), join).await;
    });
    rt.shutdown_timeout(Duration::from_secs(2));
    let action = ctl.borrow_mut().exit_action();
    if let Some(a) = action {
        run_exit_action(a);
    }
    Ok(())
}

/// Обновление после закрытия окна: движок уже остановлен и всё сохранено.
fn run_exit_action(a: ExitAction) {
    let Ok(exe) = std::env::current_exe() else { return };
    match a {
        ExitAction::Installer { path, relaunch } => {
            // поверх старой версии: та же папка, программа закрывается установщиком сама
            let mut args = vec!["/SILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/CLOSEAPPLICATIONS"];
            args.push(if platform::in_program_files(&exe) { "/ALLUSERS" } else { "/CURRENTUSER" });
            if relaunch {
                args.push("/UPDATE=1");
            }
            tracing::info!("запускаю установщик {} {}", path.display(), args.join(" "));
            if let Err(e) = std::process::Command::new(&path).args(&args).spawn() {
                tracing::error!("установщик не запустился: {e}");
            }
        }
        ExitAction::Portable { zip, relaunch } => {
            match gydm_core::update::apply_portable(&zip, &exe) {
                Ok(()) => tracing::info!("переносимая версия обновлена"),
                Err(e) => tracing::error!("обновление не встало: {e}"),
            }
            let _ = std::fs::remove_file(&zip);
            if relaunch && let Err(e) = std::process::Command::new(&exe).spawn() {
                tracing::error!("не перезапустилась: {e}");
            }
        }
    }
}

fn wire(ui: &MainWindow, ctl: &controller::Shared) {
    macro_rules! on {
        ($setter:ident, |$c:ident $(, $a:ident : $t:ty)*| $body:expr) => {{
            let w = std::rc::Rc::downgrade(ctl);
            ui.$setter(move |$($a: $t),*| {
                if let Some(rc) = w.upgrade() {
                    let mut guard = rc.borrow_mut();
                    let $c = &mut *guard;
                    $body
                }
            });
        }};
    }
    controller::wire_window(ui.window(), Some(ctl));
    controller::wire_disk(ui, ctl);
    on!(on_new_download, |c| c.new_download());
    on!(on_paste_anywhere, |c| c.paste_anywhere());
    on!(on_select_job, |c, id: i32| c.pick(id as i64));
    on!(on_select_done, |c, id: i32| c.pick(id as i64));
    on!(on_job_menu, |c, id: i32, a: slint::SharedString| c.job_action(id as i64, &a));
    on!(on_move_job, |c, id: i32, to: i32| c.move_job(id as i64, to.max(0) as usize));
    on!(on_clear_done, |c| c.clear_done());
    on!(on_sidebar_resized, |c, w: f32| c.sidebar_resized(w));
    on!(on_account, |c, id: slint::SharedString, on: bool| c.account(&id, on));
    on!(on_pause_resume, |c| c.pause_resume());
    on!(on_open_folder, |c| c.open_folder());
    on!(on_copy_link, |c| c.copy_link());
    on!(on_more, |c, a: slint::SharedString| c.more(&a));
    on!(on_toggle, |c, i: i32, shift: bool| c.toggle_row(i.max(0) as usize, shift));
    on!(on_expand, |c, i: i32| c.expand_row(i.max(0) as usize));
    on!(on_retry, |c, n: i32| c.retry(Some(n as u32)));
    on!(on_retry_all, |c| c.retry(None));
    on!(on_open_file, |c, n: i32| c.open_file(n as u32));
    on!(on_tool, |c, t: slint::SharedString| c.tool(&t));
    on!(on_ext, |c, e: slint::SharedString| c.filter_ext(&e));
    on!(on_apply_mask, |c, m: slint::SharedString| c.apply_mask(&m));
    on!(on_search_changed, |c, s: slint::SharedString| c.search_changed(&s));
    on!(on_copy_log, |c| c.copy_log());
    on!(on_tab_changed, |c, t: i32| c.tab_changed(t));
    on!(on_new_link_edited, |c, t: slint::SharedString| c.update_detected(&t));
    on!(on_new_open, |c| c.open_links());
    on!(on_new_paste, |c| c.paste_into_new());
    on!(on_new_cancel, |c| c.new_cancel());
    on!(on_new_browse, |c| c.browse(false));
    on!(on_new_start, |c, now: bool| c.new_start(now));
    on!(on_ask_answer, |c, yes: bool| c.ask_answer(yes));
    on!(on_apply_selection, |c| c.apply_selection());
    on!(on_reset_selection, |c| c.reset_selection());

    let w = std::rc::Rc::downgrade(ctl);
    ui.on_open_settings(move || {
        if let Some(c) = w.upgrade() {
            Controller::open_settings(&c);
        }
    });

    let w = std::rc::Rc::downgrade(ctl);
    ui.window().on_close_requested(move || {
        if w.upgrade().is_some_and(|c| c.borrow_mut().hide_to_tray()) {
            return slint::CloseRequestResponse::HideWindow;
        }
        let close = w.upgrade().map(|c| c.borrow_mut().close_requested()).unwrap_or(true);
        if close {
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        } else {
            slint::CloseRequestResponse::KeepWindowShown
        }
    });
}

//! Приложение: окно Slint поверх движка gydm-core.

slint::include_modules!();

pub mod accounts;
pub mod controller;
pub mod platform;
pub mod taskbar;
pub mod view;

use std::sync::Arc;
use std::time::Duration;

use gydm_core::Provider;
use gydm_core::engine::{Command, EngineBuilder};
use gydm_core::settings::{Paths, Settings};
use gydm_core::store::Store;
use slint::ComponentHandle;

use crate::accounts::{Accounts, Keys};
use crate::controller::Controller;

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
    tracing::info!("запуск gydm {}; данные: {}", env!("CARGO_PKG_VERSION"), paths.dir.display());

    let settings = Settings::load(&paths.settings);
    if !paths.settings.exists() {
        let _ = settings.save(&paths.settings);
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_name("gydm-net")
        .enable_all()
        .build()
        .expect("рантайм tokio");
    let http = gydm_core::http::client(&settings);
    let accounts = Arc::new(Accounts::new(http.clone(), Keys::from_settings(&settings)));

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
    let ctl = Controller::new(&ui, engine.clone(), providers, paths, settings, rt.handle().clone(), accounts);

    wire(&ui, &ctl);

    // события движка — каждые 100 мс
    let timer = slint::Timer::default();
    {
        let ctl = ctl.clone();
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
            ctl.borrow_mut().pump(&mut events);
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

    ui.run()?;

    tracing::info!("закрываю: останавливаю скачивание, недокачанное продолжится при следующем запуске");
    engine.send(Command::Shutdown);
    rt.block_on(async {
        let _ = tokio::time::timeout(Duration::from_secs(8), join).await;
    });
    rt.shutdown_timeout(Duration::from_secs(2));
    Ok(())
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
    on!(on_new_download, |c| c.new_download());
    on!(on_paste_anywhere, |c| c.paste_anywhere());
    on!(on_select_job, |c, id: i32| c.pick(id as i64));
    on!(on_select_done, |c, id: i32| c.pick(id as i64));
    on!(on_job_menu, |c, id: i32, a: slint::SharedString| c.job_action(id as i64, &a));
    on!(on_move_job, |c, id: i32, to: i32| c.move_job(id as i64, to.max(0) as usize));
    on!(on_clear_done, |c| c.clear_done());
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

    let w = std::rc::Rc::downgrade(ctl);
    ui.on_open_settings(move || {
        if let Some(c) = w.upgrade() {
            Controller::open_settings(&c);
        }
    });

    let w = std::rc::Rc::downgrade(ctl);
    ui.window().on_close_requested(move || {
        let close = w.upgrade().map(|c| c.borrow_mut().close_requested()).unwrap_or(true);
        if close {
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        } else {
            slint::CloseRequestResponse::KeepWindowShown
        }
    });
}

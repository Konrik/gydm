//! Скачивание одного файла с повторами — перенос цикла из `Run-Download`.
//!
//! Нет связи — не бросаем файл, ждём сколько понадобится и пробуем каждые 10 с.
//! Другая ошибка — повтор через 10 с с того же места; после 10 неудач подряд без новых
//! байтов файл получает статус «Ошибка», остальные качаются дальше.

use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::api::LogLevel;
use super::download::{Outcome, Progress, Shared, Target, download_once, file_len};
use crate::error::Error;
use crate::fmt;
use crate::model::{LinkRef, ProviderId, RemoteFile};
use crate::provider::{Ctx, Provider};

#[derive(Debug)]
pub enum WorkerResult {
    Done(Outcome),
    Failed(String),
    /// Вместо файла — веб-страница: лимит сервиса.
    Limit(String),
    Cancelled,
    DiskFull,
}

pub type LogFn = Arc<dyn Fn(LogLevel, String) + Send + Sync>;

pub struct WorkerCtx {
    pub ctx: Ctx,
    pub shared: Arc<Shared>,
    pub provider: Arc<dyn Provider>,
    pub provider_id: ProviderId,
    pub link: LinkRef,
    pub remote: RemoteFile,
    pub target: Target,
    pub rel: String,
    pub progress: Arc<AtomicU64>,
    pub received: Arc<AtomicU64>,
    /// Общий на загрузку момент, когда пропала связь.
    pub net_since: Arc<Mutex<Option<Instant>>>,
    pub fail_limit: u32,
    pub log: LogFn,
}

pub async fn run(mut w: WorkerCtx) -> WorkerResult {
    let part = w.target.part_path();
    let mut fails = 0u32;
    let delay = w.ctx.retry_delay;
    let secs = delay.as_secs().max(1);
    loop {
        let before = file_len(&part).unwrap_or(0);
        let r =
            {
                let ctx = &w.ctx;
                let provider = w.provider.clone();
                let link = &w.link;
                let remote = &w.remote;
                let progress = Progress { file: w.progress.clone(), job: w.received.clone() };
                download_once(ctx, &w.shared, &w.target, progress, || async move {
                    provider.resolve(ctx, link, remote).await
                })
                .await
            };
        w.target.first_time = false;
        w.target.fresh = true;
        match r {
            Ok(outcome) => {
                if w.net_since.lock().unwrap().take().is_some() {
                    (w.log)(LogLevel::Info, "Связь восстановилась.".into());
                }
                return WorkerResult::Done(outcome);
            }
            Err(Error::Cancelled) => return WorkerResult::Cancelled,
            // включили несколько потоков — сразу продолжаем файл частями
            Err(Error::Resegment) => {}
            Err(Error::NoRanges) => {
                (w.log)(LogLevel::Info, format!("{}: сервер не даёт качать частями — качаю одним потоком.", w.rel));
                w.target.single_stream = true;
            }
            Err(Error::DiskFull) => return WorkerResult::DiskFull,
            Err(Error::Limit(m)) => {
                (w.log)(LogLevel::Error, format!("НЕ СКАЧАЛСЯ: {} — {m}", w.rel));
                return WorkerResult::Limit(m);
            }
            Err(Error::NeedAccount(m)) => {
                (w.log)(LogLevel::Error, format!("НЕ СКАЧАЛСЯ: {} — {m}", w.rel));
                return WorkerResult::Failed(m);
            }
            Err(e) if e.is_net() => {
                let grew = file_len(&part).unwrap_or(0) > before;
                let waited = {
                    let mut ns = w.net_since.lock().unwrap();
                    if grew && ns.is_some() {
                        (w.log)(LogLevel::Info, "Связь восстановилась.".into());
                        *ns = None;
                    }
                    if ns.is_none() {
                        *ns = Some(Instant::now());
                        (w.log)(
                            LogLevel::Warn,
                            format!(
                                "Нет связи с {} ({e}). Жду и пробую каждые {secs} с — делать ничего не нужно.",
                                w.provider_id.with_name()
                            ),
                        );
                    }
                    ns.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0)
                };
                let hint = if waited > 60.0 { w.provider_id.net_hint() } else { "" };
                w.ctx.set_status(format!(
                    "Нет связи с {} уже {}. Пробую снова каждые {secs} с…{hint}",
                    w.provider_id.with_name(),
                    fmt::duration(waited.max(1.0)),
                ));
                if w.ctx.sleep(delay).await.is_err() {
                    return WorkerResult::Cancelled;
                }
            }
            Err(e) => {
                if file_len(&part).unwrap_or(0) > before {
                    fails = 0;
                } else {
                    fails += 1;
                }
                if fails >= w.fail_limit {
                    (w.log)(LogLevel::Error, format!("НЕ СКАЧАЛСЯ: {} — {e}", w.rel));
                    return WorkerResult::Failed(e.to_string());
                }
                (w.log)(
                    LogLevel::Warn,
                    format!("Сбой на {}: {e}. Повтор через {secs} с с того же места", w.remote.name),
                );
                w.ctx.set_status(format!("Сбой, жду {secs} с и продолжаю…"));
                if w.ctx.sleep(delay).await.is_err() {
                    return WorkerResult::Cancelled;
                }
            }
        }
    }
}

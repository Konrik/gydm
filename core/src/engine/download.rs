//! Скачивание одного файла за одну попытку.
//!
//! Качаем в «имя.part», докачиваем с места обрыва (Range), каждые 32 МБ принудительно
//! сбрасываем на диск. Если .part остался от прошлого запуска, обрезаем его до
//! предпоследней контрольной точки: хвост мог не успеть лечь на диск. В конце сверяем
//! длину (и контрольную сумму, если сервис её дал) и переименовываем .part в итоговое имя.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use reqwest::StatusCode;
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE};

use super::limiter::Limiter;
use super::segments::{self, MIN_SPLIT, RangeMap, map_path};
use crate::error::{Error, Result};
use crate::fmt;
use crate::model::{ConflictMode, DirectUrl, HttpMethod};
use crate::names::long_path;
use crate::provider::Ctx;

/// Каждые 32 МБ данные принудительно сбрасываются на диск.
pub const CHUNK: u64 = 32 * 1024 * 1024;
/// Пишем на диск порциями не больше 1 МБ.
const WRITE_BUF: usize = 1024 * 1024;

/// Общее для всех файлов движка.
#[derive(Default)]
pub struct Shared {
    pub limiter: Limiter,
    /// Потоков на один файл; меняется на лету из настроек.
    pub threads: AtomicU32,
}

impl Shared {
    pub fn threads(&self) -> u32 {
        self.threads.load(Ordering::Relaxed).max(1)
    }

    pub fn set_threads(&self, n: u32) {
        self.threads.store(n.clamp(1, segments::MAX_THREADS), Ordering::Relaxed);
    }
}

/// Что качаем и куда.
#[derive(Debug, Clone)]
pub struct Target {
    pub path: PathBuf,
    pub name: String,
    pub size: Option<u64>,
    pub md5: Option<String>,
    pub sha256: Option<String>,
    pub conflict: ConflictMode,
    /// Файл ещё ни разу не начинали в этой загрузке (для «Заменить»).
    pub first_time: bool,
    pub verify: bool,
    pub fresh: bool,
    /// Сервер не отдаёт файл частями — только одним потоком.
    pub single_stream: bool,
}

impl Target {
    pub fn part_path(&self) -> PathBuf {
        part_path(&self.path)
    }
}

pub fn part_path(final_path: &Path) -> PathBuf {
    let mut s = final_path.as_os_str().to_os_string();
    s.push(".part");
    PathBuf::from(s)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Скачали (или докачали).
    Downloaded,
    /// Файл уже лежал целиком.
    AlreadyThere,
    /// Правило «Пропустить».
    Skipped,
}

/// Счётчики прогресса: текущий файл и вся загрузка.
#[derive(Clone)]
pub struct Progress {
    pub file: Arc<AtomicU64>,
    pub job: Arc<AtomicU64>,
}

pub fn file_len(p: &Path) -> Option<u64> {
    fs::metadata(long_path(p)).ok().filter(|m| m.is_file()).map(|m| m.len())
}

/// Сколько байт уже есть у файла на диске (готовый или .part).
pub fn bytes_on_disk(final_path: &Path, size: Option<u64>) -> u64 {
    if let Some(l) = file_len(final_path)
        && size.is_none_or(|s| l <= s)
    {
        return l;
    }
    let part = part_path(final_path);
    if let Some(b) = segments::mapped_bytes(&part) {
        return b;
    }
    file_len(&part).unwrap_or(0)
}

pub(crate) fn remove(p: &Path) -> Result<()> {
    match fs::remove_file(long_path(p)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn rename(from: &Path, to: &Path) -> Result<()> {
    Ok(fs::rename(long_path(from), long_path(to))?)
}

pub(super) fn blocking<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(f),
        _ => f(),
    }
}

/// Одна попытка скачать файл. `resolve` даёт свежую прямую ссылку и зовётся, только если
/// действительно надо качать.
pub async fn download_once<F, Fut>(
    ctx: &Ctx,
    shared: &Arc<Shared>,
    t: &Target,
    progress: Progress,
    resolve: F,
) -> Result<Outcome>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<DirectUrl>>,
{
    let final_path = &t.path;
    let part = t.part_path();
    let map_file = map_path(&part);
    if let Some(dir) = final_path.parent() {
        fs::create_dir_all(long_path(dir))?;
    }

    if t.conflict == ConflictMode::Replace && t.first_time {
        remove(&part)?;
        remove(&map_file)?;
    }

    if let Some(len) = file_len(final_path) {
        match t.conflict {
            ConflictMode::Skip => return Ok(Outcome::Skipped),
            ConflictMode::Resume if t.size.is_none_or(|size| size == len) => {
                if !t.verify
                    || (t.md5.is_none() && t.sha256.is_none())
                    || check_hash(final_path, t.md5.as_deref(), t.sha256.as_deref()).await?
                {
                    return Ok(Outcome::AlreadyThere);
                }
            }
            ConflictMode::Resume
                if t.size.is_some_and(|size| len < size) && len >= 2 * CHUNK && file_len(&part).is_none() =>
            {
                // Старый формат без .part. До успешной проверки сохраняем оригинал.
                blocking(|| fs::copy(long_path(final_path), long_path(&part)))?;
            }
            _ => {}
        }
    }

    // карта кусков от загрузки в несколько потоков: действует, только если сходится с .part
    let mut ranges = RangeMap::load(&map_file).filter(|m| Some(m.size) == t.size && file_len(&part) == t.size);
    if ranges.is_none() {
        remove(&map_file)?;
    }
    let mut have = match &ranges {
        Some(m) => m.done_bytes(),
        None => file_len(&part).unwrap_or(0),
    };
    if ranges.is_none() {
        // Без карты полноразмерный .part может быть разреженной заготовкой.
        if t.size.is_none_or(|s| have >= s) {
            remove(&part)?;
            have = 0;
        }

        if have > 0 && !t.fresh {
            let safe = (have / CHUNK).saturating_sub(1) * CHUNK;
            let f = OpenOptions::new().write(true).open(long_path(&part))?;
            f.set_len(safe)?;
            f.sync_all()?;
            have = safe;
        }
    }

    progress.file.store(have, Ordering::Relaxed);

    let need_download = match t.size {
        Some(size) => have < size || size == 0,
        None => true,
    };
    if need_download {
        let direct = resolve().await?;
        let can_split = t.size.is_some_and(|s| s >= MIN_SPLIT) && !direct.no_resume && !t.single_stream;
        if (direct.no_resume || !can_split) && ranges.is_some() {
            // куски есть, а качать частями нельзя — начинаем файл заново одним потоком
            remove(&map_file)?;
            remove(&part)?;
            ranges = None;
            have = 0;
        }
        if direct.no_resume && have > 0 {
            have = 0;
        }
        if can_split && (ranges.is_some() || shared.threads() > 1) {
            segments::fetch(ctx, shared, t, &part, have, ranges, &direct, &progress).await?;
        } else {
            fetch(ctx, shared, t, &part, have, &direct, &progress, can_split).await?;
        }

        let got = file_len(&part).unwrap_or(0);
        if let Some(size) = t.size
            && got != size
        {
            return Err(Error::Net(format!("Связь оборвалась: получено {} из {}", fmt::size(got), fmt::size(size))));
        }
    } else if file_len(&part).is_none() {
        // размер 0 и уже есть .part нулевой длины — просто создаём файл
        File::create(long_path(&part))?;
    }

    if t.verify && (t.md5.is_some() || t.sha256.is_some()) {
        ctx.set_status(format!("Проверяю контрольную сумму: {}", t.name));
        let ok = check_hash(&part, t.md5.as_deref(), t.sha256.as_deref()).await?;
        if !ok {
            remove(&part)?;
            return Err(Error::Mismatch("Контрольная сумма не совпала — скачаю файл заново".into()));
        }
    }

    ctx.check_cancel()?;
    if t.conflict == ConflictMode::Skip {
        // Создание ссылки атомарно и никогда не заменяет появившийся файл.
        match fs::hard_link(long_path(&part), long_path(final_path)) {
            Ok(()) => {
                remove(&part)?;
                return Ok(Outcome::Downloaded);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(Outcome::Skipped),
            Err(e) => return Err(e.into()),
        }
    }
    rename(&part, final_path)?;
    Ok(Outcome::Downloaded)
}

#[allow(clippy::too_many_arguments)]
async fn fetch(
    ctx: &Ctx,
    shared: &Shared,
    t: &Target,
    part: &Path,
    mut have: u64,
    direct: &DirectUrl,
    progress: &Progress,
    can_split: bool,
) -> Result<()> {
    let mut rb = match direct.method {
        HttpMethod::Get => ctx.http.get(&direct.url),
        HttpMethod::Post => ctx.http.post(&direct.url),
    };
    for (k, v) in &direct.headers {
        rb = rb.header(k.as_str(), v.as_str());
    }
    if have > 0 {
        rb = rb.header(RANGE, format!("bytes={have}-"));
    }
    let mut resp = ctx.guard(async { Ok(rb.send().await?) }).await?;
    let status = resp.status();

    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        remove(part)?;
        return Err(Error::Http {
            code: 416, text: "сервер не дал докачку, начну файл заново".into()
        });
    }
    if !status.is_success() {
        return Err(Error::Http { code: status.as_u16(), text: status.canonical_reason().unwrap_or("").into() });
    }
    // сервер не дал докачку — с нуля
    if have > 0 && status != StatusCode::PARTIAL_CONTENT {
        have = 0;
    }
    if have > 0
        && let Some(start) = content_range_start(&resp)
        && start != have
    {
        return Err(Error::Mismatch(format!("Сервер начал не с того места ({start} вместо {have})")));
    }

    // вместо файла пришла веб-страница (например, исчерпан лимит скачивания) — в файл её не пишем
    let ctype = resp.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
    let lname = t.name.to_lowercase();
    if ctype.starts_with("text/html") && !(lname.ends_with(".html") || lname.ends_with(".htm")) {
        return Err(Error::Limit(
            "Сервис отдал веб-страницу вместо файла. Возможно, исчерпан лимит скачивания по этой ссылке — повторю позже."
                .into(),
        ));
    }

    if let Some(size) = t.size {
        let expect = size.saturating_sub(have);
        if let Some(len) = content_length(&resp)
            && len != expect
        {
            return Err(Error::Mismatch(format!("Сервер отдаёт {} вместо {}", fmt::size(len), fmt::size(expect))));
        }
    }

    let mut out = blocking(|| -> Result<File> {
        let p = long_path(part);
        let mut f = if have > 0 {
            let mut f = OpenOptions::new().write(true).open(&p)?;
            f.set_len(have)?;
            f.seek(SeekFrom::End(0))?;
            f
        } else {
            File::create(&p)?
        };
        f.flush()?;
        Ok(f)
    })?;

    let mut cur = have;
    progress.file.store(cur, Ordering::Relaxed);
    let mut buf: Vec<u8> = Vec::with_capacity(WRITE_BUF + 64 * 1024);
    loop {
        let chunk = ctx.guard(async { Ok(resp.chunk().await?) }).await;
        let chunk = match chunk {
            Ok(Some(c)) => c,
            Ok(None) => break,
            Err(e) => {
                // успели получить — пишем, чтобы не терять
                let _ = blocking(|| write_all(&mut out, &buf, true));
                return Err(e);
            }
        };
        let n = chunk.len() as u64;
        buf.extend_from_slice(&chunk);
        let crossed = (cur + n) / CHUNK > cur / CHUNK;
        cur += n;
        progress.file.store(cur, Ordering::Relaxed);
        progress.job.fetch_add(n, Ordering::Relaxed);
        if buf.len() >= WRITE_BUF || crossed {
            blocking(|| write_all(&mut out, &buf, crossed))?;
            buf.clear();
        }
        tokio::select! { _ = shared.limiter.take(n) => {}, _ = ctx.cancel.cancelled() => {} }
        if ctx.cancel.is_cancelled() {
            let _ = blocking(|| write_all(&mut out, &buf, true));
            return Err(Error::Cancelled);
        }
        // включили несколько потоков — сбрасываем на диск и продолжаем файл частями
        if can_split && shared.threads() > 1 && t.size.is_some_and(|s| s.saturating_sub(cur) >= MIN_SPLIT) {
            blocking(|| write_all(&mut out, &buf, true))?;
            return Err(Error::Resegment);
        }
    }
    blocking(|| write_all(&mut out, &buf, true))?;
    Ok(())
}

fn write_all(out: &mut File, buf: &[u8], sync: bool) -> Result<()> {
    if !buf.is_empty() {
        out.write_all(buf)?;
    }
    if sync {
        out.flush()?;
        out.sync_data()?;
    }
    Ok(())
}

fn content_length(resp: &reqwest::Response) -> Option<u64> {
    resp.headers().get(CONTENT_LENGTH)?.to_str().ok()?.trim().parse().ok()
}

fn content_range_start(resp: &reqwest::Response) -> Option<u64> {
    // bytes 100-199/200
    let v = resp.headers().get(CONTENT_RANGE)?.to_str().ok()?;
    let rest = v.trim().strip_prefix("bytes")?.trim();
    rest.split('-').next()?.trim().parse().ok()
}

async fn check_hash(part: &Path, md5: Option<&str>, sha256: Option<&str>) -> Result<bool> {
    use md5::Digest;
    let p = long_path(part);
    let md5 = md5.map(|s| s.to_lowercase());
    let sha = sha256.map(|s| s.to_lowercase());
    tokio::task::spawn_blocking(move || -> Result<bool> {
        let mut f = File::open(&p)?;
        let mut buf = vec![0u8; 4 * 1024 * 1024];
        // одной контрольной суммы достаточно: md5 быстрее
        if let Some(want) = md5 {
            let mut h = md5::Md5::new();
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            return Ok(hex(&h.finalize()) == want);
        }
        if let Some(want) = sha {
            let mut h = sha2::Sha256::new();
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            return Ok(hex(&h.finalize()) == want);
        }
        Ok(true)
    })
    .await
    .map_err(|e| Error::other(e.to_string()))?
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

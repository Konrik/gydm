//! Один файл в несколько потоков (как в ускорителях загрузки).
//!
//! Файл качается частями, каждая своим соединением с `Range`, прямо в «имя.part» нужного
//! размера. Какие куски уже лежат на диске, записано рядом в «имя.part.map»; запись туда
//! попадает только после сброса данных на диск (каждые 32 МБ у каждой части),
//! поэтому после обрыва или выключения питания докачивается только то, чего нет в карте.
//!
//! Число потоков можно менять прямо во время скачивания: лишние части останавливаются,
//! а новые забирают вторую половину самой большой из оставшихся.

use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use reqwest::header::{CONTENT_RANGE, CONTENT_TYPE, RANGE};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::download::{CHUNK, Progress, Shared, Target, blocking};
use crate::error::{Error, Result};
use crate::model::{DirectUrl, HttpMethod};
use crate::names::long_path;
use crate::provider::Ctx;

/// Файлы меньше этого качаются одним потоком: выигрыша нет.
pub const MIN_SPLIT: u64 = 4 * 1024 * 1024;
/// Самая маленькая часть, которую ещё имеет смысл отдать новому потоку.
const MIN_PIECE: u64 = 1024 * 1024;
/// Больше потоков на файл не даём: сервисы начинают отказывать.
pub const MAX_THREADS: u32 = 16;
const WRITE_BUF: usize = 1024 * 1024;

pub fn map_path(part: &Path) -> PathBuf {
    let mut s = part.as_os_str().to_os_string();
    s.push(".map");
    PathBuf::from(s)
}

/// Какие куски файла уже на диске.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeMap {
    pub size: u64,
    /// Отсортированные непересекающиеся [начало, конец).
    pub done: Vec<(u64, u64)>,
}

impl RangeMap {
    pub fn new(size: u64) -> Self {
        RangeMap { size, done: Vec::new() }
    }

    pub fn add(&mut self, a: u64, b: u64) {
        let b = b.min(self.size);
        if a >= b {
            return;
        }
        self.done.push((a, b));
        self.done.sort_unstable();
        let mut out: Vec<(u64, u64)> = Vec::with_capacity(self.done.len());
        for &(s, e) in &self.done {
            match out.last_mut() {
                Some(last) if s <= last.1 => last.1 = last.1.max(e),
                _ => out.push((s, e)),
            }
        }
        self.done = out;
    }

    pub fn done_bytes(&self) -> u64 {
        self.done.iter().map(|(a, b)| b - a).sum()
    }

    pub fn complete(&self) -> bool {
        self.done_bytes() >= self.size
    }

    /// Чего нет ни на диске, ни в работе у потоков.
    pub fn gaps(&self, busy: &[(u64, u64)]) -> Vec<(u64, u64)> {
        let mut taken = self.clone();
        for &(a, b) in busy {
            taken.add(a, b);
        }
        let mut out = Vec::new();
        let mut cur = 0;
        for &(a, b) in &taken.done {
            if a > cur {
                out.push((cur, a));
            }
            cur = cur.max(b);
        }
        if cur < self.size {
            out.push((cur, self.size));
        }
        out
    }

    pub fn load(p: &Path) -> Option<RangeMap> {
        let text = std::fs::read_to_string(long_path(p)).ok()?;
        let mut lines = text.lines();
        if lines.next()? != "gydm-ranges 1" {
            return None;
        }
        let size = lines.next()?.strip_prefix("size ")?.trim().parse().ok()?;
        let mut m = RangeMap::new(size);
        for l in lines {
            let mut it = l.split_whitespace();
            let (Some(a), Some(b)) = (it.next(), it.next()) else { continue };
            m.add(a.parse().ok()?, b.parse().ok()?);
        }
        Some(m)
    }

    pub fn save(&self, p: &Path) -> std::io::Result<()> {
        let mut text = format!("gydm-ranges 1\nsize {}\n", self.size);
        for (a, b) in &self.done {
            text.push_str(&format!("{a} {b}\n"));
        }
        let tmp = {
            let mut s = p.as_os_str().to_os_string();
            s.push(".tmp");
            PathBuf::from(s)
        };
        {
            let mut f = File::create(long_path(&tmp))?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(long_path(&tmp), long_path(p))
    }
}

/// Сколько байт файла на диске по карте, если она есть.
pub fn mapped_bytes(part: &Path) -> Option<u64> {
    RangeMap::load(&map_path(part)).map(|m| m.done_bytes())
}

/// Файл «с дырками»: на NTFS запись в конец большого файла иначе заставляет Windows
/// сначала заполнить нулями всё до этого места.
#[cfg(windows)]
fn set_sparse(f: &File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    let mut ret = 0u32;
    unsafe {
        DeviceIoControl(
            f.as_raw_handle() as _,
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut ret,
            std::ptr::null_mut(),
        );
    }
}

#[cfg(not(windows))]
fn set_sparse(_f: &File) {}

/// Одна часть: качает [start, end), `end` может уменьшиться, когда часть делят.
struct Seg {
    start: u64,
    end: AtomicU64,
    /// До куда уже записано в файл.
    pos: AtomicU64,
    cancel: CancellationToken,
    born: Instant,
}

struct Common {
    ctx: Ctx,
    shared: Arc<Shared>,
    part: PathBuf,
    map_file: PathBuf,
    map: Mutex<RangeMap>,
    direct: DirectUrl,
    progress: Progress,
    name: String,
}

impl Common {
    fn record(&self, a: u64, b: u64) -> Result<()> {
        if a >= b {
            return Ok(());
        }
        // под замком: две части не должны писать карту одновременно
        let mut m = self.map.lock().unwrap();
        m.add(a, b);
        m.save(&self.map_file)?;
        Ok(())
    }
}

/// Скачать недостающие куски файла в несколько потоков.
#[allow(clippy::too_many_arguments)]
pub(super) async fn fetch(
    ctx: &Ctx,
    shared: &Arc<Shared>,
    t: &Target,
    part: &Path,
    have_prefix: u64,
    ranges: Option<RangeMap>,
    direct: &DirectUrl,
    progress: &Progress,
) -> Result<()> {
    let size = t.size.ok_or_else(|| Error::other("размер файла неизвестен"))?;
    let map_file = map_path(part);
    let map = ranges.unwrap_or_else(|| {
        let mut m = RangeMap::new(size);
        m.add(0, have_prefix);
        m
    });
    map.save(&map_file)?;
    blocking(|| -> Result<()> {
        let p = long_path(part);
        let f = OpenOptions::new().write(true).create(true).truncate(false).open(&p)?;
        set_sparse(&f);
        f.set_len(size)?;
        f.sync_all()?;
        Ok(())
    })?;
    progress.file.store(map.done_bytes(), Ordering::Relaxed);

    let common = Arc::new(Common {
        ctx: ctx.clone(),
        shared: shared.clone(),
        part: part.to_path_buf(),
        map_file: map_file.clone(),
        map: Mutex::new(map),
        direct: direct.clone(),
        progress: progress.clone(),
        name: t.name.clone(),
    });

    let mut set: JoinSet<(Arc<Seg>, Result<()>)> = JoinSet::new();
    let mut segs: Vec<Arc<Seg>> = Vec::new();
    let mut errors = 0u32;
    let mut done_at_error = 0u64;
    let mut wait_until: Option<Instant> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(300));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let result: Result<()> = loop {
        if ctx.cancel.is_cancelled() {
            break Err(Error::Cancelled);
        }
        let want = shared.threads().clamp(1, MAX_THREADS) as usize;
        // меньше потоков — останавливаем самые новые части, их остаток вернётся в общий пул
        let mut live: Vec<&Arc<Seg>> = segs.iter().filter(|s| !s.cancel.is_cancelled()).collect();
        live.sort_by_key(|s| s.born);
        while live.len() > want {
            if let Some(s) = live.pop() {
                s.cancel.cancel();
            }
        }
        let mut live_n = live.len();
        if wait_until.is_none_or(|w| w <= Instant::now()) {
            wait_until = None;
            while live_n < want {
                let busy: Vec<(u64, u64)> = segs.iter().map(|s| (s.start, s.end.load(Ordering::Relaxed))).collect();
                let gaps = common.map.lock().unwrap().gaps(&busy);
                let (a, b) =
                    if let Some(&g) = gaps.first() {
                        g
                    } else {
                        // свободного нет — делим пополам самую большую из идущих частей
                        let Some(big) = segs.iter().filter(|s| !s.cancel.is_cancelled()).max_by_key(|s| {
                            s.end.load(Ordering::Relaxed).saturating_sub(s.pos.load(Ordering::Relaxed))
                        }) else {
                            break;
                        };
                        let (pos, end) = (big.pos.load(Ordering::Relaxed), big.end.load(Ordering::Relaxed));
                        let rest = end.saturating_sub(pos);
                        if rest < 2 * MIN_PIECE {
                            break;
                        }
                        let mid = (pos + rest / 2) & !(64 * 1024 - 1);
                        big.end.store(mid, Ordering::Relaxed);
                        (mid, end)
                    };
                let seg = Arc::new(Seg {
                    start: a,
                    end: AtomicU64::new(b),
                    pos: AtomicU64::new(a),
                    cancel: ctx.cancel.child_token(),
                    born: Instant::now(),
                });
                segs.push(seg.clone());
                let c = common.clone();
                set.spawn(async move {
                    let r = run_segment(&c, &seg).await;
                    (seg, r)
                });
                live_n += 1;
            }
        }
        if set.is_empty() {
            if common.map.lock().unwrap().complete() {
                break Ok(());
            }
            if wait_until.is_none() {
                break Err(Error::other("не удалось распределить части файла"));
            }
        }
        tokio::select! {
            Some(r) = set.join_next() => {
                let (seg, r) = match r {
                    Ok(v) => v,
                    Err(e) => break Err(Error::other(format!("поток скачивания упал: {e}"))),
                };
                segs.retain(|s| !Arc::ptr_eq(s, &seg));
                match r {
                    Ok(()) => {}
                    Err(Error::Cancelled) if !ctx.cancel.is_cancelled() => {}
                    Err(Error::Cancelled) => break Err(Error::Cancelled),
                    Err(e @ (Error::NoRanges | Error::Limit(_) | Error::DiskFull | Error::Io(_))) => break Err(e),
                    Err(e) => {
                        let now_done = common.map.lock().unwrap().done_bytes();
                        if now_done > done_at_error {
                            errors = 0;
                            done_at_error = now_done;
                        }
                        errors += 1;
                        tracing::debug!("часть {}: {e}", common.name);
                        if errors >= 4 {
                            break Err(e);
                        }
                        wait_until = Some(Instant::now() + Duration::from_millis(800 * errors as u64));
                    }
                }
            }
            _ = tick.tick() => {}
            _ = ctx.cancel.cancelled() => {}
        }
    };

    // остановить остальные части и дождаться, пока они сбросят данные на диск
    for s in &segs {
        s.cancel.cancel();
    }
    while set.join_next().await.is_some() {}
    let m = {
        let m = common.map.lock().unwrap();
        let _ = m.save(&map_file);
        m.clone()
    };
    match result {
        Ok(()) => {
            progress.file.store(size, Ordering::Relaxed);
            let _ = std::fs::remove_file(long_path(&map_file));
            Ok(())
        }
        Err(e) => {
            progress.file.store(m.done_bytes(), Ordering::Relaxed);
            Err(e)
        }
    }
}

async fn run_segment(c: &Common, seg: &Seg) -> Result<()> {
    let mut ctx = c.ctx.clone();
    ctx.cancel = seg.cancel.clone();
    let start = seg.pos.load(Ordering::Relaxed);
    let end = seg.end.load(Ordering::Relaxed);
    if start >= end {
        return Ok(());
    }
    let mut rb = match c.direct.method {
        HttpMethod::Get => ctx.http.get(&c.direct.url),
        HttpMethod::Post => ctx.http.post(&c.direct.url),
    };
    for (k, v) in &c.direct.headers {
        rb = rb.header(k.as_str(), v.as_str());
    }
    rb = rb.header(RANGE, format!("bytes={start}-{}", end - 1));
    let mut resp = ctx.guard(async { Ok(rb.send().await?) }).await?;
    let status = resp.status();
    if status == StatusCode::OK {
        return Err(Error::NoRanges);
    }
    if !status.is_success() {
        return Err(Error::Http { code: status.as_u16(), text: status.canonical_reason().unwrap_or("").into() });
    }
    let ctype = resp.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
    let lname = c.name.to_lowercase();
    if ctype.starts_with("text/html") && !(lname.ends_with(".html") || lname.ends_with(".htm")) {
        return Err(Error::Limit(
            "Сервис отдал веб-страницу вместо файла. Возможно, исчерпан лимит скачивания по этой ссылке — повторю позже."
                .into(),
        ));
    }
    let got_start = resp
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().strip_prefix("bytes")?.trim().split('-').next()?.trim().parse::<u64>().ok());
    if got_start != Some(start) {
        return Err(Error::Mismatch(format!("Сервер начал часть не с того места ({got_start:?} вместо {start})")));
    }

    let mut out = blocking(|| -> Result<File> {
        let mut f = OpenOptions::new().write(true).open(long_path(&c.part))?;
        f.seek(SeekFrom::Start(start))?;
        Ok(f)
    })?;
    let mut cur = start;
    let mut synced = start;
    let mut buf: Vec<u8> = Vec::with_capacity(WRITE_BUF + 64 * 1024);

    let flush = |out: &mut File, buf: &mut Vec<u8>, cur: u64, synced: &mut u64, sync: bool| -> Result<()> {
        blocking(|| -> Result<()> {
            if !buf.is_empty() {
                out.write_all(buf)?;
            }
            if sync {
                out.flush()?;
                out.sync_data()?;
            }
            Ok(())
        })?;
        buf.clear();
        seg.pos.store(cur, Ordering::Relaxed);
        if sync {
            c.record(*synced, cur)?;
            *synced = cur;
        }
        Ok(())
    };

    loop {
        let limit = seg.end.load(Ordering::Relaxed);
        if cur >= limit {
            break;
        }
        let chunk = ctx.guard(async { Ok(resp.chunk().await?) }).await;
        let chunk = match chunk {
            Ok(Some(ch)) => ch,
            Ok(None) => break,
            Err(e) => {
                let _ = flush(&mut out, &mut buf, cur, &mut synced, true);
                return Err(e);
            }
        };
        let limit = seg.end.load(Ordering::Relaxed);
        let take = (chunk.len() as u64).min(limit.saturating_sub(cur)) as usize;
        buf.extend_from_slice(&chunk[..take]);
        let n = take as u64;
        let crossed = (cur + n - synced) >= CHUNK;
        cur += n;
        c.progress.file.fetch_add(n, Ordering::Relaxed);
        c.progress.job.fetch_add(n, Ordering::Relaxed);
        if buf.len() >= WRITE_BUF || crossed {
            flush(&mut out, &mut buf, cur, &mut synced, crossed)?;
        }
        tokio::select! { _ = c.shared.limiter.take(n) => {}, _ = ctx.cancel.cancelled() => {} }
        if ctx.cancel.is_cancelled() {
            let _ = flush(&mut out, &mut buf, cur, &mut synced, true);
            return Err(Error::Cancelled);
        }
    }
    flush(&mut out, &mut buf, cur, &mut synced, true)?;
    if cur < seg.end.load(Ordering::Relaxed) {
        return Err(Error::Net("связь оборвалась посреди части файла".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_merge_and_gaps() {
        let mut m = RangeMap::new(100);
        m.add(10, 20);
        m.add(30, 40);
        m.add(18, 31);
        assert_eq!(m.done, vec![(10, 40)]);
        assert_eq!(m.done_bytes(), 30);
        assert_eq!(m.gaps(&[]), vec![(0, 10), (40, 100)]);
        assert_eq!(m.gaps(&[(40, 70)]), vec![(0, 10), (70, 100)]);
        m.add(0, 10);
        m.add(40, 200);
        assert!(m.complete());
        assert!(m.gaps(&[]).is_empty());
    }

    #[test]
    fn map_file_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.part.map");
        let mut m = RangeMap::new(1000);
        m.add(0, 100);
        m.add(500, 600);
        m.save(&p).unwrap();
        assert_eq!(RangeMap::load(&p), Some(m));
        std::fs::write(&p, "мусор").unwrap();
        assert_eq!(RangeMap::load(&p), None);
    }
}

use super::*;
use futures_util::{StreamExt, stream};
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use tokio::{fs, sync::watch};
use tokio_util::io::ReaderStream;

impl Disk {
    async fn mkdir(&self, path: &str) -> Result<()> {
        let response = self.request(Method::PUT, "/resources").query(&[("path", path)]).send().await?;
        // Повтор после отмены может попасть в уже созданный каталог.
        if response.status() == 409 && self.resource(path, 0).await.is_ok_and(|item| item.is_dir()) {
            return Ok(());
        }
        check_write(response, WriteStep::Folder).await?;
        Ok(())
    }

    async fn put(
        &self,
        remote: &str,
        local: &Path,
        meta: &std::fs::Metadata,
        pause: &mut watch::Receiver<bool>,
        mut progress: impl FnMut(u64, UploadPhase),
    ) -> Result<()> {
        for retry in [false, true] {
            ready(pause).await?;
            if retry {
                let current = fs::symlink_metadata(local).await?;
                if !current.is_file() || current.len() != meta.len() || current.modified().ok() != meta.modified().ok()
                {
                    return Err(Error::Mismatch("Файл изменился. Повторите отправку.".into()));
                }
            }
            progress(0, if retry { UploadPhase::Renew } else { UploadPhase::Link });
            // Первый блок читаем параллельно с запросом временной ссылки.
            // Размер буфера не зависит от размера видео.
            let open = async {
                let file = fs::File::open(local).await?;
                let mut parts = ReaderStream::with_capacity(file, 256 * 1024);
                let first = parts.next().await.transpose()?;
                Ok::<_, Error>(stream::iter(first.map(Ok)).chain(parts))
            };
            let (href, parts) = tokio::try_join!(self.href("/resources/upload", remote), open)?;
            ready(pause).await?;
            progress(0, UploadPhase::Connect);
            let result = self.send_file(&href, parts, meta.len(), pause, &mut progress).await;
            if retry || !matches!(result, Err(Error::Http { code: 401 | 403, .. })) {
                result?;
                progress(meta.len(), UploadPhase::Complete);
                return Ok(());
            }
        }
        unreachable!()
    }

    async fn send_file(
        &self,
        href: &str,
        parts: impl futures_util::Stream<Item = std::io::Result<tokio_util::bytes::Bytes>> + Send + Unpin + 'static,
        size: u64,
        pause: &watch::Receiver<bool>,
        progress: &mut impl FnMut(u64, UploadPhase),
    ) -> Result<()> {
        let sent = Arc::new(AtomicU64::new(0));
        let body = stream::unfold((parts, pause.clone(), sent.clone()), |(mut parts, mut pause, bytes)| async move {
            // При паузе не читаем следующий блок. Уже переданные HTTP-клиенту
            // данные могут ещё некоторое время уходить в сеть.
            ready(&mut pause).await.ok()?;
            let chunk = parts.next().await?;
            if let Ok(data) = &chunk {
                bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
            }
            Some((chunk, (parts, pause, bytes)))
        });
        let request = self
            .http
            .put(href)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header(CONTENT_LENGTH, size)
            .body(reqwest::Body::wrap_stream(body))
            .send();
        tokio::pin!(request);
        let mut last = 0;
        let mut changed = tokio::time::Instant::now();
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        loop {
            tokio::select! {
                r = &mut request => {
                    check_write(r.map_err(reqwest::Error::without_url)?, WriteStep::Transfer).await?;
                    if sent.load(Ordering::Relaxed) != size {
                        return Err(Error::Mismatch("Размер файла изменился при отправке.".into()));
                    }
                    return Ok(());
                }
                _ = tick.tick() => {
                    let n = sent.load(Ordering::Relaxed);
                    if n != last || *pause.borrow() {
                        last = n;
                        changed = tokio::time::Instant::now();
                    } else if changed.elapsed() > TIMEOUT {
                        return Err(Error::Net("Яндекс Диск не отвечает.".into()));
                    }
                    if !*pause.borrow() {
                        let phase = if n == size { UploadPhase::Confirm } else if n == 0 { UploadPhase::Connect } else { UploadPhase::Sending };
                        progress(n, phase);
                    }
                }
            }
        }
    }
}

async fn ready(pause: &mut watch::Receiver<bool>) -> Result<()> {
    pause.wait_for(|v| !*v).await.map(|_| ()).map_err(|_| Error::Cancelled)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UploadPhase {
    #[default]
    Prepare,
    Folder,
    FolderReady,
    Link,
    Renew,
    Connect,
    Sending,
    Confirm,
    Complete,
}

#[derive(Default)]
pub struct UploadReport {
    pub files: usize,
    pub folders: usize,
    pub errors: usize,
    pub first_error: Option<String>,
}

impl Disk {
    /// Файлы отправляем по одному. При конфликте не трогаем существующий файл
    /// и продолжаем с остальными. По ссылкам за пределы выбранной папки не идём.
    pub async fn upload(
        &self,
        folder: &str,
        paths: Vec<PathBuf>,
        mut progress: impl FnMut(&str, u64, u64, usize),
    ) -> UploadReport {
        let (_tx, pause) = watch::channel(false);
        self.upload_controlled(folder, paths, pause, |name, sent, size, done, _| progress(name, sent, size, done)).await
    }

    pub async fn upload_controlled(
        &self,
        folder: &str,
        paths: Vec<PathBuf>,
        mut pause: watch::Receiver<bool>,
        mut progress: impl FnMut(&str, u64, u64, usize, UploadPhase),
    ) -> UploadReport {
        let mut report = UploadReport::default();
        let mut stack: Vec<_> = paths.into_iter().rev().map(|p| (p, folder.to_owned())).collect();
        while let Some((path, parent)) = stack.pop() {
            let name = path.file_name().and_then(|s| s.to_str());
            let result: Result<()> = async {
                let name = name.ok_or_else(|| Error::other("Некорректное имя файла."))?;
                ready(&mut pause).await?;
                let remote = child(&parent, name)?;
                let meta = fs::symlink_metadata(&path).await?;
                if meta.is_dir() {
                    progress(name, 0, 0, report.files, UploadPhase::Folder);
                    let mut dir = fs::read_dir(&path).await?;
                    self.mkdir(&remote).await?;
                    report.folders += 1;
                    progress(name, 0, 0, report.files, UploadPhase::FolderReady);
                    while let Some(entry) = dir.next_entry().await? {
                        stack.push((entry.path(), remote.clone()));
                    }
                } else if meta.is_file() {
                    self.put(&remote, &path, &meta, &mut pause, |n, phase| {
                        progress(name, n, meta.len(), report.files, phase)
                    })
                    .await?;
                    report.files += 1;
                } else {
                    return Err(Error::other("Ссылки и специальные файлы пропущены."));
                }
                Ok(())
            }
            .await;
            if let Err(e) = result {
                report.errors += 1;
                let stop = matches!(
                    e,
                    Error::NeedAccount(_) | Error::Limit(_) | Error::Http { code: 401 | 403 | 429 | 507, .. }
                );
                // Причина остановки всей отправки важнее предыдущего конфликта имён.
                if stop || report.first_error.is_none() {
                    report.first_error = Some(format!("{} — {e}", name.unwrap_or("Файл")));
                }
                if stop {
                    break;
                }
            }
        }
        report
    }
}

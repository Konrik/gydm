//! Обновления: последняя версия на GitHub, скачивание и установка.
//!
//! Установленная версия обновляется установщиком поверх старой (тот же AppId в Inno Setup,
//! та же папка, очередь и настройки не трогаются). Переносимая — заменой gydm.exe рядом:
//! запущенный .exe Windows переименовать даёт, поэтому старый становится gydm.exe.old
//! и удаляется при следующем запуске.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::{Error, Result};

pub const REPO: &str = "Konrik/gydm";
pub const API: &str = "https://api.github.com";

/// Текущая версия; для проверки обновлений можно притвориться старой через `GYDM_PRETEND_VERSION`.
pub fn current_version() -> String {
    std::env::var("GYDM_PRETEND_VERSION")
        .ok()
        .filter(|v| parse_version(v).is_some())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
}

/// «v1.2.3», «1.2», «1.2.3-beta» → (1, 2, 3).
pub fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let s = s.trim().trim_start_matches(['v', 'V']);
    let core = s.split(['-', '+', ' ']).next()?;
    let mut it = core.split('.');
    let a = it.next()?.parse().ok()?;
    let b = it.next().map(|x| x.parse().ok()).unwrap_or(Some(0))?;
    let c = it.next().map(|x| x.parse().ok()).unwrap_or(Some(0))?;
    Some((a, b, c))
}

pub fn is_newer(remote: &str, current: &str) -> bool {
    match (parse_version(remote), parse_version(current)) {
        (Some(r), Some(c)) => r > c,
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    /// Без «v»: 0.2.0
    pub version: String,
    pub notes: String,
    pub page: String,
    pub setup_url: Option<String>,
    pub portable_url: Option<String>,
    pub macos_url: Option<String>,
    pub digests: std::collections::HashMap<String, String>,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    digest: Option<String>,
}

/// Последний выпуск (без черновиков и пробных).
pub async fn latest(http: &reqwest::Client, api: &str) -> Result<Release> {
    let url = format!("{api}/repos/{REPO}/releases/latest");
    let resp = http
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await?;
    let code = resp.status();
    if code.as_u16() == 404 {
        return Err(Error::Mismatch("Выпусков пока нет".into()));
    }
    if !code.is_success() {
        return Err(Error::Http { code: code.as_u16(), text: code.canonical_reason().unwrap_or("").into() });
    }
    let r: GhRelease = resp.json().await?;
    if r.draft || r.prerelease {
        return Err(Error::Mismatch("Последний выпуск — пробный".into()));
    }
    let version = r.tag_name.trim().trim_start_matches(['v', 'V']).to_string();
    let find = |suffix: &str| {
        r.assets.iter().find(|a| a.name.to_lowercase().ends_with(suffix)).map(|a| a.browser_download_url.clone())
    };
    Ok(Release {
        notes: clean_notes(r.body.as_deref().unwrap_or("")),
        page: r.html_url,
        setup_url: find("-setup.exe"),
        portable_url: find("-portable.zip"),
        macos_url: find("-macos-arm64.zip"),
        digests: r.assets.iter().filter_map(|a| Some((a.browser_download_url.clone(), a.digest.clone()?))).collect(),
        version,
    })
}

/// Markdown описания выпуска — в простой текст для окна.
pub fn clean_notes(md: &str) -> String {
    let mut out = Vec::new();
    for l in md.lines() {
        let t = l.trim_end();
        let t = t.trim_start_matches('#').trim_start();
        let t = if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            format!("• {rest}")
        } else {
            t.to_string()
        };
        out.push(t.replace("**", "").replace('`', ""));
    }
    let text = out.join("\n");
    text.trim().to_string()
}

/// Как стоит программа.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    /// Через установщик: рядом есть unins000.exe.
    Installed,
    /// Переносимая: просто папка с gydm.exe.
    Portable,
}

pub fn install_kind(exe: &Path) -> InstallKind {
    let dir = exe.parent().unwrap_or(Path::new("."));
    let has_uninstaller = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten().any(|e| {
                let n = e.file_name().to_string_lossy().to_lowercase();
                n.starts_with("unins") && n.ends_with(".exe")
            })
        })
        .unwrap_or(false);
    if has_uninstaller { InstallKind::Installed } else { InstallKind::Portable }
}

/// Скачать файл обновления; `progress(получено, всего)`.
pub async fn download(
    http: &reqwest::Client,
    url: &str,
    dest: &Path,
    digest: &str,
    mut progress: impl FnMut(u64, Option<u64>),
) -> Result<()> {
    if let Some(d) = dest.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut resp = http.get(url).send().await?;
    let code = resp.status();
    if !code.is_success() {
        return Err(Error::Http { code: code.as_u16(), text: code.canonical_reason().unwrap_or("").into() });
    }
    let total = resp.content_length();
    let tmp = dest.with_extension("download");
    let mut f = std::fs::File::create(&tmp)?;
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    let mut got = 0u64;
    loop {
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(60), resp.chunk())
            .await
            .map_err(|_| Error::Net("сервер не отвечает".into()))??;
        let Some(c) = chunk else { break };
        hash.update(&c);
        f.write_all(&c)?;
        got += c.len() as u64;
        progress(got, total);
    }
    f.sync_all()?;
    drop(f);
    if total.is_some_and(|t| t != got) {
        return Err(Error::Net("загрузка обновления оборвалась".into()));
    }
    let actual = hash.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>();
    if !digest.eq_ignore_ascii_case(&format!("sha256:{actual}")) {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::Mismatch("Контрольная сумма обновления не совпадает с GitHub.".into()));
    }
    std::fs::rename(&tmp, dest)?;
    Ok(())
}

/// Имя старого .exe после замены.
pub fn old_exe(exe: &Path) -> PathBuf {
    let mut s = exe.as_os_str().to_os_string();
    s.push(".old");
    PathBuf::from(s)
}

/// Переносимая версия: достать gydm.exe из архива и поставить на место запущенного.
pub fn apply_portable(zip_path: &Path, exe: &Path) -> Result<()> {
    let f = std::fs::File::open(zip_path)?;
    let mut zip = zip::ZipArchive::new(f).map_err(|e| Error::Mismatch(format!("архив обновления повреждён: {e}")))?;
    let mut idx = None;
    for i in 0..zip.len() {
        let e = zip.by_index(i).map_err(|e| Error::Mismatch(e.to_string()))?;
        let name = e.name().map(|n| n.replace('\\', "/").to_lowercase()).unwrap_or_default();
        if name.rsplit('/').next() == Some("gydm.exe") {
            idx = Some(i);
            break;
        }
    }
    let i = idx.ok_or_else(|| Error::Mismatch("в архиве обновления нет gydm.exe".into()))?;
    let mut entry = zip.by_index(i).map_err(|e| Error::Mismatch(e.to_string()))?;
    let new = exe.with_extension("exe.new");
    {
        let mut out = std::fs::File::create(&new)?;
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = entry.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
        }
        out.sync_all()?;
    }
    let old = old_exe(exe);
    let _ = std::fs::remove_file(&old);
    std::fs::rename(exe, &old)?;
    if let Err(e) = std::fs::rename(&new, exe) {
        // вернуть как было
        let _ = std::fs::rename(&old, exe);
        return Err(e.into());
    }
    Ok(())
}

/// После обновления переносимой версии: убрать старый .exe.
pub fn cleanup(exe: &Path) {
    let _ = std::fs::remove_file(old_exe(exe));
    let _ = std::fs::remove_file(exe.with_extension("exe.new"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("v0.2.0"), Some((0, 2, 0)));
        assert_eq!(parse_version("1.10"), Some((1, 10, 0)));
        assert_eq!(parse_version("2.0.1-beta"), Some((2, 0, 1)));
        assert_eq!(parse_version("abc"), None);
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.2.0"));
    }

    #[test]
    fn notes_to_text() {
        let t = clean_notes("## Что нового\n\n- **Логотипы** сервисов\n- `gydm.exe` быстрее");
        assert_eq!(t, "Что нового\n\n• Логотипы сервисов\n• gydm.exe быстрее");
    }

    #[test]
    fn portable_swap() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("gydm.exe");
        std::fs::write(&exe, b"old").unwrap();
        let zp = dir.path().join("u.zip");
        {
            let mut z = zip::ZipWriter::new(std::fs::File::create(&zp).unwrap());
            z.start_file("data/README.txt", zip::write::SimpleFileOptions::default()).unwrap();
            z.write_all(b"readme").unwrap();
            z.start_file("gydm.exe", zip::write::SimpleFileOptions::default()).unwrap();
            z.write_all(b"new").unwrap();
            z.finish().unwrap();
        }
        apply_portable(&zp, &exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert_eq!(std::fs::read(old_exe(&exe)).unwrap(), b"old");
        cleanup(&exe);
        assert!(!old_exe(&exe).exists());
        assert_eq!(install_kind(&exe), InstallKind::Portable);
        std::fs::write(dir.path().join("unins000.exe"), b"").unwrap();
        assert_eq!(install_kind(&exe), InstallKind::Installed);
    }

    #[tokio::test]
    async fn latest_from_github_api() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/repos/{REPO}/releases/latest")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "tag_name": "v0.3.1",
                "html_url": "https://github.com/x",
                "body": "- Новое",
                "assets": [
                    {"name": "gydm-0.3.1-setup.exe", "browser_download_url": "https://dl/setup.exe"},
                    {"name": "gydm-0.3.1-portable.zip", "browser_download_url": "https://dl/p.zip"}
                ]
            })))
            .mount(&srv)
            .await;
        let r = latest(&reqwest::Client::new(), &srv.uri()).await.unwrap();
        assert_eq!(r.version, "0.3.1");
        assert_eq!(r.setup_url.as_deref(), Some("https://dl/setup.exe"));
        assert_eq!(r.portable_url.as_deref(), Some("https://dl/p.zip"));
        assert_eq!(r.notes, "• Новое");
    }
}

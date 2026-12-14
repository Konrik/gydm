//! Связь с системой: буфер обмена, уведомления, открыть папку, тема Windows.

use std::path::Path;

pub fn clipboard_text() -> Option<String> {
    arboard::Clipboard::new().ok()?.get_text().ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn set_clipboard(text: &str) -> bool {
    arboard::Clipboard::new().and_then(|mut c| c.set_text(text.to_string())).is_ok()
}

/// Имя приложения для уведомлений и панели задач Windows (AppUserModelID).
pub const AUMID: &str = "GYDM.Downloader";

/// Уведомление. Щелчок по нему открывает `folder` в Проводнике.
pub fn notify(title: &str, body: &str, folder: Option<&Path>) {
    if let Err(e) = imp::notify(title, body, folder) {
        tracing::warn!("уведомление не показалось: {e}");
    }
}

/// Один раз при запуске: имя и значок для уведомлений, своя кнопка в панели задач.
pub fn register_app(data_dir: &Path) {
    imp::register_app(data_dir);
}

/// Запуск вместе с Windows: строка в HKCU\…\Run с путём к текущему gydm.exe.
pub fn set_autostart(on: bool) -> Result<(), String> {
    imp::set_autostart(on)
}

/// Программа стоит в Program Files (обновлять установщиком для всех пользователей).
pub fn in_program_files(exe: &Path) -> bool {
    let p = exe.to_string_lossy().to_lowercase();
    ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .any(|d| !d.is_empty() && p.starts_with(&d.to_lowercase()))
}

#[cfg(windows)]
mod imp {
    use std::path::Path;

    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    use windows::core::HSTRING;
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW};

    use super::AUMID;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn xml(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
    }

    fn set_str(key: &str, name: &str, value: &str) -> Result<(), String> {
        let (k, n, v) = (wide(key), wide(name), wide(value));
        let r = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                k.as_ptr(),
                n.as_ptr(),
                REG_SZ,
                v.as_ptr() as *const _,
                (v.len() * 2) as u32,
            )
        };
        if r == 0 { Ok(()) } else { Err(format!("реестр: код {r}")) }
    }

    pub fn notify(title: &str, body: &str, folder: Option<&Path>) -> Result<(), String> {
        // activationType="protocol": Windows сама откроет папку, даже если окно уже закрыто
        let launch = folder
            .and_then(|f| url::Url::from_directory_path(f).ok())
            .map(|u| format!(r#" activationType="protocol" launch="{}""#, xml(u.as_str())))
            .unwrap_or_default();
        let text = format!(
            r#"<toast{launch}><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual></toast>"#,
            xml(title),
            xml(body)
        );
        let show = || -> windows::core::Result<()> {
            let doc = XmlDocument::new()?;
            doc.LoadXml(&HSTRING::from(text.as_str()))?;
            let toast = ToastNotification::CreateToastNotification(&doc)?;
            ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(AUMID))?.Show(&toast)
        };
        show().map_err(|e| e.to_string())
    }

    pub fn register_app(data_dir: &Path) {
        let icon = data_dir.join("gydm.png");
        if std::fs::write(&icon, include_bytes!("../ui/icon.png")).is_err() {
            tracing::warn!("не записался значок для уведомлений");
        }
        let key = format!("Software\\Classes\\AppUserModelId\\{AUMID}");
        let r = set_str(&key, "DisplayName", "GYDM")
            .and_then(|_| set_str(&key, "IconUri", &icon.display().to_string()))
            .and_then(|_| set_str(&key, "IconBackgroundColor", "FF2563EB"));
        if let Err(e) = r {
            tracing::warn!("приложение не зарегистрировалось для уведомлений: {e}");
        }
        unsafe {
            let id = HSTRING::from(AUMID);
            let _ = windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(&id);
        }
    }

    const RUN: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";

    pub fn set_autostart(on: bool) -> Result<(), String> {
        if on {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            set_str(RUN, "GYDM", &format!("\"{}\" --autostart", exe.display()))
        } else {
            let (k, n) = (wide(RUN), wide("GYDM"));
            let r = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, k.as_ptr(), n.as_ptr()) };
            // 2 — значения и так нет
            if r == 0 || r == 2 { Ok(()) } else { Err(format!("реестр: код {r}")) }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::path::Path;

    fn show_notification(title: &str, body: &str) -> Result<(), String> {
        let mut n = notify_rust::Notification::new();
        n.summary(title).body(body).appname("GYDM");
        n.show().map(|_| ()).map_err(|e| e.to_string())
    }

    #[cfg(target_os = "macos")]
    pub fn notify(title: &str, body: &str, _folder: Option<&Path>) -> Result<(), String> {
        use std::sync::{LazyLock, mpsc};

        // На главном потоке notify-rust прокручивает цикл AppKit при ожидании доставки.
        // Это может повторно вызвать Slint, пока контроллер обрабатывает завершение загрузки.
        static NOTIFICATIONS: LazyLock<Result<mpsc::Sender<(String, String)>, String>> = LazyLock::new(|| {
            let (send, receive) = mpsc::channel::<(String, String)>();
            std::thread::Builder::new()
                .name("gydm-notify".into())
                .spawn(move || {
                    for (title, body) in receive {
                        tracing::debug!("отправляю уведомление macOS");
                        if let Err(e) = show_notification(&title, &body) {
                            tracing::warn!("уведомление не показалось: {e}");
                        } else {
                            tracing::debug!("уведомление macOS отправлено");
                        }
                    }
                })
                .map_err(|e| e.to_string())?;
            Ok(send)
        });

        NOTIFICATIONS.as_ref().map_err(Clone::clone)?.send((title.into(), body.into())).map_err(|e| e.to_string())
    }

    #[cfg(not(target_os = "macos"))]
    pub fn notify(title: &str, body: &str, _folder: Option<&Path>) -> Result<(), String> {
        show_notification(title, body)
    }

    pub fn register_app(_data_dir: &Path) {}

    pub fn set_autostart(_on: bool) -> Result<(), String> {
        Ok(())
    }
}

/// Открыть папку в Проводнике. Если папки ещё нет — ближайшую существующую выше.
pub fn open_folder(p: &Path) -> bool {
    let mut cur = Some(p);
    while let Some(c) = cur {
        if c.is_dir() {
            return opener::open(c).is_ok();
        }
        cur = c.parent();
    }
    false
}

/// Показать файл в Проводнике (выделенным).
pub fn reveal(p: &Path) -> bool {
    if p.exists() { opener::reveal(p).is_ok() } else { open_folder(p) }
}

pub fn open_url(url: &str) -> bool {
    opener::open_browser(url).is_ok()
}

/// Тёмная ли тема в системе.
#[cfg(windows)]
pub fn system_dark() -> bool {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    let key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0".encode_utf16().collect();
    let val: Vec<u16> = "AppsUseLightTheme\0".encode_utf16().collect();
    let mut data: u32 = 1;
    let mut size = std::mem::size_of::<u32>() as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            &mut data as *mut u32 as *mut _,
            &mut size,
        )
    };
    r == 0 && data == 0
}

#[cfg(not(windows))]
pub fn system_dark() -> bool {
    std::env::var("GTK_THEME").map(|t| t.to_lowercase().contains("dark")).unwrap_or(false)
}

/// Шрифт интерфейса: Inter встроен в приложение.
pub fn ui_font() -> &'static str {
    "Inter"
}

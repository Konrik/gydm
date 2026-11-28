//! Связь с системой: буфер обмена, уведомления, открыть папку, тема Windows.

use std::path::Path;

pub fn clipboard_text() -> Option<String> {
    arboard::Clipboard::new().ok()?.get_text().ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn set_clipboard(text: &str) -> bool {
    arboard::Clipboard::new().and_then(|mut c| c.set_text(text.to_string())).is_ok()
}

pub fn notify(title: &str, body: &str) {
    let mut n = notify_rust::Notification::new();
    n.summary(title).body(body).appname("Загрузчик");
    if let Err(e) = n.show() {
        tracing::warn!("уведомление не показалось: {e}");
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

//! Значок в трее и единственный экземпляр программы.
//!
//! Крестик прячет окно в трей (по умолчанию), загрузки идут дальше. В меню значка:
//! «Открыть GYDM», «Пауза всех» / «Продолжить все», «Выход». Повторный запуск gydm.exe
//! не открывает вторую копию, а показывает окно уже запущенной.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Что выбрали в трее.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Show,
    PauseAll,
    ResumeAll,
    Quit,
}

/// Что показать в меню трея.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrayState {
    pub tooltip: String,
    /// true — пункт «Продолжить все», false — «Пауза всех».
    pub resume: bool,
    pub pause_enabled: bool,
}

/// Запуск: первая копия программы или уже есть другая.
pub enum Instance {
    /// Мы первые; флаг поднимется, когда программу запустят ещё раз.
    First(Arc<AtomicBool>),
    /// Программа уже работает — ей отправлена просьба показать окно.
    Other,
}

/// Имя для общей метки: своё для каждой папки данных (установленная и переносимая — разные программы).
#[cfg_attr(not(windows), allow(dead_code))]
fn instance_name(data_dir: &Path) -> String {
    // FNV-1a: одинаковый результат во всех версиях программы
    let mut h: u64 = 0xcbf29ce484222325;
    for b in data_dir.to_string_lossy().to_lowercase().bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("Local\\GYDM.Downloader.{h:016x}")
}

pub fn single_instance(data_dir: &Path) -> Instance {
    imp::single_instance(&instance_name(data_dir))
}

pub use imp::Tray;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::sync::atomic::Ordering;
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};

    pub fn single_instance(name: &str) -> Instance {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: имя — строка с нулём на конце; событие с автосбросом, без прав доступа по умолчанию.
        let h = unsafe { CreateEventW(std::ptr::null(), 0, 0, wide.as_ptr()) };
        if h.is_null() {
            tracing::warn!("метка единственного запуска не создалась");
            return Instance::First(Arc::new(AtomicBool::new(false)));
        }
        // SAFETY: читаем код ошибки сразу после CreateEventW.
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            // SAFETY: h — открытое событие.
            unsafe { SetEvent(h) };
            return Instance::Other;
        }
        let flag = Arc::new(AtomicBool::new(false));
        let f = flag.clone();
        let h = h as usize;
        std::thread::Builder::new()
            .name("gydm-instance".into())
            .spawn(move || {
                loop {
                    // SAFETY: событие живёт до конца процесса.
                    unsafe { WaitForSingleObject(h as _, INFINITE) };
                    f.store(true, Ordering::SeqCst);
                }
            })
            .ok();
        Instance::First(flag)
    }

    pub struct Tray {
        icon: TrayIcon,
        open: MenuItem,
        pause: MenuItem,
        quit: MenuItem,
        shown: TrayState,
    }

    impl Tray {
        pub fn new() -> Option<Tray> {
            // значок программы из ресурсов .exe (build.rs кладёт его под номером 1)
            let icon = match Icon::from_resource(1, None) {
                Ok(i) => i,
                Err(e) => {
                    tracing::warn!("значок для трея не загрузился: {e}");
                    return None;
                }
            };
            let open = MenuItem::new("Открыть GYDM", true, None);
            let pause = MenuItem::new("Пауза всех", false, None);
            let quit = MenuItem::new("Выход", true, None);
            let menu = Menu::new();
            let sep = PredefinedMenuItem::separator();
            if let Err(e) = menu.append_items(&[&open, &pause, &sep, &quit]) {
                tracing::warn!("меню трея не собралось: {e}");
                return None;
            }
            let icon = TrayIconBuilder::new()
                .with_icon(icon)
                .with_tooltip("GYDM")
                .with_menu(Box::new(menu))
                .with_menu_on_left_click(false)
                .build()
                .map_err(|e| tracing::warn!("значок в трее не появился: {e}"))
                .ok()?;
            Some(Tray { icon, open, pause, quit, shown: TrayState { tooltip: "GYDM".into(), ..Default::default() } })
        }

        /// Что нажали с прошлого раза.
        pub fn poll(&self) -> Vec<TrayAction> {
            let mut out = Vec::new();
            while let Ok(e) = TrayIconEvent::receiver().try_recv() {
                match e {
                    TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }
                    | TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => out.push(TrayAction::Show),
                    _ => {}
                }
            }
            while let Ok(e) = MenuEvent::receiver().try_recv() {
                if e.id == *self.open.id() {
                    out.push(TrayAction::Show);
                } else if e.id == *self.pause.id() {
                    out.push(if self.shown.resume { TrayAction::ResumeAll } else { TrayAction::PauseAll });
                } else if e.id == *self.quit.id() {
                    out.push(TrayAction::Quit);
                }
            }
            out
        }

        pub fn update(&mut self, s: TrayState) {
            if s == self.shown {
                return;
            }
            if s.tooltip != self.shown.tooltip {
                let _ = self.icon.set_tooltip(Some(&s.tooltip));
            }
            self.pause.set_text(if s.resume { "Продолжить все" } else { "Пауза всех" });
            self.pause.set_enabled(s.pause_enabled);
            self.shown = s;
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub fn single_instance(_name: &str) -> Instance {
        Instance::First(Arc::new(AtomicBool::new(false)))
    }

    /// Вне Windows трея нет: окно закрывается как обычно.
    pub struct Tray;

    impl Tray {
        pub fn new() -> Option<Tray> {
            None
        }
        pub fn poll(&self) -> Vec<TrayAction> {
            Vec::new()
        }
        pub fn update(&mut self, _s: TrayState) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_depends_on_folder_only() {
        let a = instance_name(Path::new(r"C:\Users\A\AppData\Roaming\Загрузчик"));
        let b = instance_name(Path::new(r"c:\users\a\appdata\roaming\загрузчик"));
        let c = instance_name(Path::new(r"D:\gydm\data"));
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.starts_with("Local\\GYDM.Downloader."));
    }
}

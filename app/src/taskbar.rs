//! Общий процент на кнопке приложения в панели задач Windows (ITaskbarList3).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarState {
    None,
    Normal,
    #[allow(dead_code)]
    Paused,
    #[allow(dead_code)]
    Error,
}

#[cfg(windows)]
mod imp {
    use super::TaskbarState;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    };
    use windows::Win32::UI::Shell::{
        ITaskbarList3, TBPF_ERROR, TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_PAUSED, TaskbarList,
    };

    pub struct Taskbar {
        list: Option<ITaskbarList3>,
        last: Option<(TaskbarState, u64)>,
    }

    impl Taskbar {
        pub fn new() -> Self {
            let list = unsafe {
                // окно winit уже живёт в STA; повторный вызов безвреден
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
                    .ok()
                    .filter(|l| l.HrInit().is_ok())
            };
            Taskbar { list, last: None }
        }

        pub fn set(&mut self, window: &slint::Window, state: TaskbarState, done: u64, total: u64) {
            let Some(list) = &self.list else { return };
            let permille = if total == 0 { 0 } else { (done.min(total) as u128 * 1000 / total as u128) as u64 };
            if self.last == Some((state, permille)) {
                return;
            }
            let wh = window.window_handle();
            let Ok(h) = wh.window_handle() else { return };
            let RawWindowHandle::Win32(w) = h.as_raw() else { return };
            let hwnd = HWND(w.hwnd.get() as *mut core::ffi::c_void);
            unsafe {
                let flag = match state {
                    TaskbarState::None => TBPF_NOPROGRESS,
                    TaskbarState::Normal => TBPF_NORMAL,
                    TaskbarState::Paused => TBPF_PAUSED,
                    TaskbarState::Error => TBPF_ERROR,
                };
                let _ = list.SetProgressState(hwnd, flag);
                if state != TaskbarState::None {
                    let _ = list.SetProgressValue(hwnd, permille, 1000);
                }
            }
            self.last = Some((state, permille));
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::TaskbarState;

    pub struct Taskbar;

    impl Taskbar {
        pub fn new() -> Self {
            Taskbar
        }

        pub fn set(&mut self, _window: &slint::Window, _state: TaskbarState, _done: u64, _total: u64) {}
    }
}

pub use imp::Taskbar;

impl Default for Taskbar {
    fn default() -> Self {
        Taskbar::new()
    }
}

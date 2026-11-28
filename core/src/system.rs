//! Связь с системой: запрет сна и свободное место на диске.

use std::path::Path;
use std::sync::mpsc;

/// Не даёт Windows уснуть, пока идёт скачивание.
///
/// `SetThreadExecutionState` действует на поток, который его вызвал, поэтому держим
/// для этого отдельный долгоживущий поток.
pub struct SleepGuard {
    tx: mpsc::Sender<bool>,
}

impl Default for SleepGuard {
    fn default() -> Self {
        SleepGuard::new()
    }
}

impl SleepGuard {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel::<bool>();
        std::thread::Builder::new()
            .name("gydm-sleep-guard".into())
            .spawn(move || {
                let mut on = false;
                while let Ok(want) = rx.recv() {
                    if want != on {
                        set_awake(want);
                        on = want;
                    }
                }
                if on {
                    set_awake(false);
                }
            })
            .ok();
        SleepGuard { tx }
    }

    pub fn set(&self, awake: bool) {
        let _ = self.tx.send(awake);
    }
}

#[cfg(windows)]
fn set_awake(on: bool) {
    use windows_sys::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
    unsafe {
        if on {
            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
        } else {
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

#[cfg(not(windows))]
fn set_awake(on: bool) {
    tracing::debug!(on, "запрет сна (только в Windows)");
}

/// Свободное место на диске, где лежит папка (или ближайшая существующая папка выше).
pub fn free_space(path: &Path) -> Option<u64> {
    let mut p = Some(path);
    while let Some(cur) = p {
        if cur.exists() {
            return fs4::available_space(cur).ok();
        }
        p = cur.parent();
    }
    None
}

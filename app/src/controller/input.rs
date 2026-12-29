//! Обрабатываем события до того, как Slint отдаст их полю ввода или всему окну.
use super::*;
use slint::platform::WindowEvent as SlintEvent;
use slint::winit_030::winit::event::{ElementState, MouseButton, WindowEvent};
use slint::winit_030::winit::keyboard::{Key, KeyCode, ModifiersState, PhysicalKey};
use slint::winit_030::{EventResult, WinitWindowAccessor};

fn shortcut(mods: ModifiersState, code: PhysicalKey, logical: &Key) -> Option<&'static str> {
    let command = if cfg!(target_os = "macos") { ModifiersState::SUPER } else { ModifiersState::CONTROL };
    // Сохраняем AltGr, обычный ввод и раскладки с собственными латинскими сочетаниями.
    if mods != command && !(mods == command | ModifiersState::SHIFT && code == KeyCode::KeyZ) {
        return None;
    }
    if !matches!(logical, Key::Character(s) if !s.is_ascii() || s.chars().any(char::is_control)) {
        return None;
    }
    match code {
        PhysicalKey::Code(KeyCode::KeyV) => Some("v"),
        PhysicalKey::Code(KeyCode::KeyC) => Some("c"),
        PhysicalKey::Code(KeyCode::KeyX) => Some("x"),
        PhysicalKey::Code(KeyCode::KeyA) => Some("a"),
        PhysicalKey::Code(KeyCode::KeyZ) => Some("z"),
        PhysicalKey::Code(KeyCode::KeyY) => Some("y"),
        PhysicalKey::Code(KeyCode::KeyN) => Some("n"),
        _ => None,
    }
}

pub(crate) fn wire_window(window: &slint::Window, main: Option<&Shared>) {
    let mut mods = ModifiersState::empty();
    let ctl = main.map(Rc::downgrade);
    window.on_winit_window_event(move |window, event| {
        match event {
            WindowEvent::ModifiersChanged(m) => mods = m.state(),
            WindowEvent::Focused(false) => mods = ModifiersState::empty(),
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: button @ (MouseButton::Back | MouseButton::Forward),
                ..
            } => {
                if let Some(ctl) = ctl.as_ref().and_then(std::rc::Weak::upgrade)
                    && let Ok(mut c) = ctl.try_borrow_mut()
                    && c.navigate_disk(*button == MouseButton::Forward)
                {
                    return EventResult::PreventDefault;
                }
            }
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => {
                if mods == ModifiersState::ALT
                    && event.state == ElementState::Pressed
                    && !event.repeat
                    && matches!(event.physical_key, PhysicalKey::Code(KeyCode::ArrowLeft | KeyCode::ArrowRight))
                    && let Some(ctl) = ctl.as_ref().and_then(std::rc::Weak::upgrade)
                    && let Ok(mut c) = ctl.try_borrow_mut()
                    && c.navigate_disk(event.physical_key == KeyCode::ArrowRight)
                {
                    return EventResult::PreventDefault;
                }
                if let Some(key) = shortcut(mods, event.physical_key, &event.logical_key) {
                    // Штатные действия Slint сохраняют выделение, курсор, undo и защиту пароля.
                    let text = key.into();
                    window.dispatch_event(match event.state {
                        ElementState::Pressed if event.repeat => SlintEvent::KeyPressRepeated { text },
                        ElementState::Pressed => SlintEvent::KeyPressed { text },
                        ElementState::Released => SlintEvent::KeyReleased { text },
                    });
                    return EventResult::PreventDefault;
                }
            }
            WindowEvent::HoveredFile(_) | WindowEvent::HoveredFileCancelled | WindowEvent::DroppedFile(_) => {
                if let Some(ctl) = ctl.as_ref().and_then(std::rc::Weak::upgrade)
                    && let Ok(mut c) = ctl.try_borrow_mut()
                {
                    match event {
                        WindowEvent::DroppedFile(p) => c.drop_file(p.clone()),
                        _ => c.hover_files(matches!(event, WindowEvent::HoveredFile(_))),
                    }
                }
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_edit_shortcuts_ignore_keyboard_layout() {
        let cmd = if cfg!(target_os = "macos") { ModifiersState::SUPER } else { ModifiersState::CONTROL };
        for (code, letter, key) in [
            (KeyCode::KeyV, "м", "v"),
            (KeyCode::KeyV, "М", "v"),
            (KeyCode::KeyA, "ф", "a"),
            (KeyCode::KeyC, "с", "c"),
            (KeyCode::KeyX, "ч", "x"),
            (KeyCode::KeyZ, "я", "z"),
        ] {
            let char = Key::Character(letter.into());
            assert_eq!(shortcut(cmd, code.into(), &char), Some(key));
            assert_eq!(shortcut(ModifiersState::empty(), code.into(), &char), None);
            assert_eq!(shortcut(cmd | ModifiersState::ALT, code.into(), &char), None);
            assert_eq!(shortcut(cmd, code.into(), &Key::Character(key.into())), None);
        }
    }
}

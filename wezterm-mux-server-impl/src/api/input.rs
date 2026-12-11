use wezterm_term::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
fn map_named_key(key: &str) -> Option<KeyCode> {
    match key {
        "Enter" => Some(KeyCode::Enter),
        "Backspace" => Some(KeyCode::Backspace),
        "Tab" => Some(KeyCode::Tab),
        "Escape" | "Esc" => Some(KeyCode::Escape),
        "ArrowUp" | "Up" => Some(KeyCode::UpArrow),
        "ArrowDown" | "Down" => Some(KeyCode::DownArrow),
        "ArrowLeft" | "Left" => Some(KeyCode::LeftArrow),
        "ArrowRight" | "Right" => Some(KeyCode::RightArrow),
        "Home" => Some(KeyCode::Home),
        "End" => Some(KeyCode::End),
        "PageUp" => Some(KeyCode::PageUp),
        "PageDown" => Some(KeyCode::PageDown),
        "Insert" => Some(KeyCode::Insert),
        "Delete" | "Del" => Some(KeyCode::Delete),
        _ => {
            if let Some(rest) = key.strip_prefix('F') {
                if let Ok(n) = rest.parse::<u8>() {
                    if (1..=24).contains(&n) {
                        return Some(KeyCode::Function(n));
                    }
                }
            }
            None
        }
    }
}

fn map_dom_code(code: &str, shift: bool) -> Option<KeyCode> {
    if let Some(kc) = map_named_key(code) {
        return Some(kc);
    }
    match code {
        "NumpadEnter" => Some(KeyCode::Enter),
        "Space" => Some(KeyCode::Char(' ')),
        "BracketLeft" => Some(KeyCode::Char(if shift { '{' } else { '[' })),
        "BracketRight" => Some(KeyCode::Char(if shift { '}' } else { ']' })),
        "Backslash" => Some(KeyCode::Char(if shift { '|' } else { '\\' })),
        "Semicolon" => Some(KeyCode::Char(if shift { ':' } else { ';' })),
        "Quote" => Some(KeyCode::Char(if shift { '"' } else { '\'' })),
        "Comma" => Some(KeyCode::Char(if shift { '<' } else { ',' })),
        "Period" => Some(KeyCode::Char(if shift { '>' } else { '.' })),
        "Slash" => Some(KeyCode::Char(if shift { '?' } else { '/' })),
        "Backquote" => Some(KeyCode::Char(if shift { '~' } else { '`' })),
        "Minus" => Some(KeyCode::Char(if shift { '_' } else { '-' })),
        "Equal" => Some(KeyCode::Char(if shift { '+' } else { '=' })),
        _ => {
            if let Some(rest) = code.strip_prefix("Key") {
                if rest.len() == 1 {
                    let b = rest.as_bytes()[0];
                    if b.is_ascii_uppercase() {
                        let ch = if shift {
                            b as char
                        } else {
                            (b as char).to_ascii_lowercase()
                        };
                        return Some(KeyCode::Char(ch));
                    }
                }
            } else if let Some(rest) = code.strip_prefix("Digit") {
                if rest.len() == 1 && rest.as_bytes()[0].is_ascii_digit() {
                    return Some(KeyCode::Char(rest.as_bytes()[0] as char));
                }
            }
            None
        }
    }
}

pub(super) fn map_dom_key(
    code: &str,
    key: &str,
    shift: bool,
    ctrl: bool,
    alt: bool,
    meta: bool,
) -> Option<(KeyCode, KeyModifiers)> {
    match key {
        "Shift" | "Control" | "Alt" | "Meta" | "CapsLock" | "NumLock" | "ScrollLock"
        | "AltGraph" | "OS" | "Super" | "Hyper" | "Dead" | "Process" | "Compose" => {
            return None;
        }
        _ => {}
    }

    let mut mods = KeyModifiers::NONE;
    if shift {
        mods |= KeyModifiers::SHIFT;
    }
    if ctrl {
        mods |= KeyModifiers::CTRL;
    }
    if alt {
        mods |= KeyModifiers::ALT;
    }
    if meta {
        mods |= KeyModifiers::SUPER;
    }

    if let Some(kc) = map_named_key(key) {
        return Some((kc, mods));
    }

    let mut chars = key.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        if ctrl {
            if ch.is_ascii() {
                if !shift && ch.is_ascii_uppercase() {
                    return Some((KeyCode::Char(ch.to_ascii_lowercase()), mods));
                }
                if ch.is_ascii_punctuation() && shift {
                    return Some((KeyCode::Char(ch), mods & !KeyModifiers::SHIFT));
                }
                return Some((KeyCode::Char(ch), mods));
            }
            if let Some(kc) = map_dom_code(code, shift) {
                return Some((kc, mods));
            }
        }
        if !ctrl && !alt && !meta && shift && ch != ' ' {
            mods &= !KeyModifiers::SHIFT;
        }
        return Some((KeyCode::Char(ch), mods));
    }

    let kc = map_dom_code(code, shift)?;
    if !ctrl && !alt && !meta && shift {
        if let KeyCode::Char(ch) = kc {
            if ch != ' ' {
                mods &= !KeyModifiers::SHIFT;
            }
        }
    }
    Some((kc, mods))
}

pub(super) fn map_mouse_event(
    kind: &str,
    button: Option<&str>,
    col: i64,
    row: i64,
    shift: bool,
    ctrl: bool,
    alt: bool,
    cols: usize,
    rows: usize,
) -> Option<(MouseEvent, bool)> {
    let mut modifiers = KeyModifiers::NONE;
    if shift {
        modifiers |= KeyModifiers::SHIFT;
    }
    if ctrl {
        modifiers |= KeyModifiers::CTRL;
    }
    if alt {
        modifiers |= KeyModifiers::ALT;
    }

    let x = col.clamp(0, cols.saturating_sub(1) as i64) as usize;
    let y = row.clamp(0, rows.saturating_sub(1) as i64);

    let (ev_kind, ev_button, marks_input) = match kind {
        "wheel" => {
            let b = match button {
                Some("wheelUp") => MouseButton::WheelUp(1),
                Some("wheelDown") => MouseButton::WheelDown(1),
                Some("wheelLeft") => MouseButton::WheelLeft(1),
                Some("wheelRight") => MouseButton::WheelRight(1),
                _ => return None,
            };
            (MouseEventKind::Press, b, true)
        }
        "press" => {
            let b = match button {
                Some("left") => MouseButton::Left,
                Some("middle") => MouseButton::Middle,
                Some("right") => MouseButton::Right,
                _ => return None,
            };
            (MouseEventKind::Press, b, true)
        }
        "release" => {
            let b = match button {
                Some("left") => MouseButton::Left,
                Some("middle") => MouseButton::Middle,
                Some("right") => MouseButton::Right,
                _ => MouseButton::None,
            };
            (MouseEventKind::Release, b, false)
        }
        "move" => {
            let b = match button {
                Some("left") => MouseButton::Left,
                Some("middle") => MouseButton::Middle,
                Some("right") => MouseButton::Right,
                _ => MouseButton::None,
            };
            (MouseEventKind::Move, b, false)
        }
        _ => return None,
    };

    Some((
        MouseEvent {
            kind: ev_kind,
            x,
            y,
            x_pixel_offset: 0,
            y_pixel_offset: 0,
            button: ev_button,
            modifiers,
        },
        marks_input,
    ))
}

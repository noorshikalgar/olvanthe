//! Key presses to the bytes a terminal program reads.

/// Modifier state for a key press.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

/// Bytes for a named key (as GPUI names them: "enter", "up", "f5", "a", …).
///
/// Printable text without Ctrl is not handled here: the UI sends the typed
/// characters as they come. `app_cursor` is the terminal's "application
/// cursor keys" mode (vim, less), which changes how arrows are encoded.
pub fn key_bytes(key: &str, mods: Mods, app_cursor: bool) -> Option<Vec<u8>> {
    let csi_mod = modifier_param(mods);
    let arrow = |final_byte: u8| -> Vec<u8> {
        match csi_mod {
            Some(m) => format!("\x1b[1;{m}{}", final_byte as char).into_bytes(),
            None if app_cursor => vec![0x1b, b'O', final_byte],
            None => vec![0x1b, b'[', final_byte],
        }
    };
    let tilde = |n: u8| -> Vec<u8> {
        match csi_mod {
            Some(m) => format!("\x1b[{n};{m}~").into_bytes(),
            None => format!("\x1b[{n}~").into_bytes(),
        }
    };
    // Keys encoded as CSI sequences carry Alt in their modifier parameter;
    // every other key gets an ESC prefix for Alt instead.
    let carries_mods =
        matches!(
            key,
            "up" | "down"
                | "right"
                | "left"
                | "home"
                | "end"
                | "insert"
                | "delete"
                | "pageup"
                | "pagedown"
        ) || (key.starts_with('f') && key.len() > 1 && key[1..].parse::<u8>().is_ok());
    let bytes = match key {
        "enter" => b"\r".to_vec(),
        "tab" if mods.shift => b"\x1b[Z".to_vec(),
        "tab" => b"\t".to_vec(),
        "escape" => b"\x1b".to_vec(),
        "backspace" if mods.ctrl => vec![0x08],
        "backspace" => vec![0x7f],
        "space" if mods.ctrl => vec![0x00],
        "space" => b" ".to_vec(),
        "up" => arrow(b'A'),
        "down" => arrow(b'B'),
        "right" => arrow(b'C'),
        "left" => arrow(b'D'),
        "home" => arrow(b'H'),
        "end" => arrow(b'F'),
        "insert" => tilde(2),
        "delete" => tilde(3),
        "pageup" => tilde(5),
        "pagedown" => tilde(6),
        "f1" => fkey(b'P', csi_mod),
        "f2" => fkey(b'Q', csi_mod),
        "f3" => fkey(b'R', csi_mod),
        "f4" => fkey(b'S', csi_mod),
        "f5" => tilde(15),
        "f6" => tilde(17),
        "f7" => tilde(18),
        "f8" => tilde(19),
        "f9" => tilde(20),
        "f10" => tilde(21),
        "f11" => tilde(23),
        "f12" => tilde(24),
        k if mods.ctrl && k.len() == 1 => {
            let c = k.as_bytes()[0];
            match c {
                b'a'..=b'z' => vec![c - b'a' + 1],
                b'@' | b'2' => vec![0x00],
                b'[' | b'3' => vec![0x1b],
                b'\\' | b'4' => vec![0x1c],
                b']' | b'5' => vec![0x1d],
                b'^' | b'6' => vec![0x1e],
                b'_' | b'-' | b'7' => vec![0x1f],
                b'/' => vec![0x1f],
                b'8' => vec![0x7f],
                _ => return None,
            }
        }
        _ => return None,
    };
    if mods.alt && !carries_mods {
        let mut v = vec![0x1b];
        v.extend(bytes);
        return Some(v);
    }
    Some(bytes)
}

/// xterm modifier parameter: 1 + shift(1) + alt(2) + ctrl(4); `None` when no modifier.
fn modifier_param(m: Mods) -> Option<u8> {
    let n = (m.shift as u8) | (m.alt as u8) << 1 | (m.ctrl as u8) << 2;
    (n != 0).then_some(n + 1)
}

fn fkey(final_byte: u8, m: Option<u8>) -> Vec<u8> {
    match m {
        Some(m) => format!("\x1b[1;{m}{}", final_byte as char).into_bytes(),
        None => vec![0x1b, b'O', final_byte],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Mods = Mods {
        ctrl: false,
        alt: false,
        shift: false,
    };
    const CTRL: Mods = Mods {
        ctrl: true,
        alt: false,
        shift: false,
    };
    const ALT: Mods = Mods {
        ctrl: false,
        alt: true,
        shift: false,
    };

    #[test]
    fn basic_keys() {
        assert_eq!(key_bytes("enter", NONE, false).unwrap(), b"\r");
        assert_eq!(key_bytes("backspace", NONE, false).unwrap(), [0x7f]);
        assert_eq!(key_bytes("escape", NONE, false).unwrap(), [0x1b]);
        assert_eq!(key_bytes("delete", NONE, false).unwrap(), b"\x1b[3~");
        assert_eq!(key_bytes("f1", NONE, false).unwrap(), b"\x1bOP");
        assert_eq!(key_bytes("f5", NONE, false).unwrap(), b"\x1b[15~");
    }

    #[test]
    fn arrows_follow_cursor_mode() {
        assert_eq!(key_bytes("up", NONE, false).unwrap(), b"\x1b[A");
        assert_eq!(key_bytes("up", NONE, true).unwrap(), b"\x1bOA");
        assert_eq!(key_bytes("left", CTRL, false).unwrap(), b"\x1b[1;5D");
    }

    #[test]
    fn ctrl_letters_are_control_codes() {
        assert_eq!(key_bytes("c", CTRL, false).unwrap(), [0x03]);
        assert_eq!(key_bytes("d", CTRL, false).unwrap(), [0x04]);
        assert_eq!(key_bytes("l", CTRL, false).unwrap(), [0x0c]);
        assert!(
            key_bytes("c", NONE, false).is_none(),
            "plain text comes from the typed characters"
        );
    }

    #[test]
    fn alt_prefixes_escape() {
        assert_eq!(key_bytes("backspace", ALT, false).unwrap(), [0x1b, 0x7f]);
        assert_eq!(
            key_bytes(
                "b",
                Mods {
                    ctrl: true,
                    alt: true,
                    shift: false
                },
                false
            )
            .unwrap(),
            [0x1b, 0x02]
        );
    }
}

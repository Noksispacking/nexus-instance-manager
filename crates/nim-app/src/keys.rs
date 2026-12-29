//! egui keys to PC/AT set 1 scancodes, by physical position on a US keyboard.
//! The instance's own keyboard layout turns them into characters, as for a real
//! keyboard plugged into it.

use eframe::egui::Key;

/// The scancode for `key`; 0xE0xx for extended keys. `None` for keys with none.
pub fn scancode(key: Key) -> Option<u16> {
    Some(match key {
        Key::Escape => 0x01,
        Key::Num1 | Key::Exclamationmark => 0x02,
        Key::Num2 => 0x03,
        Key::Num3 => 0x04,
        Key::Num4 => 0x05,
        Key::Num5 => 0x06,
        Key::Num6 => 0x07,
        Key::Num7 => 0x08,
        Key::Num8 => 0x09,
        Key::Num9 => 0x0A,
        Key::Num0 => 0x0B,
        Key::Minus => 0x0C,
        Key::Equals | Key::Plus => 0x0D,
        Key::Backspace => 0x0E,
        Key::Tab => 0x0F,
        Key::Q => 0x10,
        Key::W => 0x11,
        Key::E => 0x12,
        Key::R => 0x13,
        Key::T => 0x14,
        Key::Y => 0x15,
        Key::U => 0x16,
        Key::I => 0x17,
        Key::O => 0x18,
        Key::P => 0x19,
        Key::OpenBracket | Key::OpenCurlyBracket => 0x1A,
        Key::CloseBracket | Key::CloseCurlyBracket => 0x1B,
        Key::Enter => 0x1C,
        Key::A => 0x1E,
        Key::S => 0x1F,
        Key::D => 0x20,
        Key::F => 0x21,
        Key::G => 0x22,
        Key::H => 0x23,
        Key::J => 0x24,
        Key::K => 0x25,
        Key::L => 0x26,
        Key::Semicolon | Key::Colon => 0x27,
        Key::Quote => 0x28,
        Key::Backtick => 0x29,
        Key::Backslash | Key::Pipe => 0x2B,
        Key::Z => 0x2C,
        Key::X => 0x2D,
        Key::C => 0x2E,
        Key::V => 0x2F,
        Key::B => 0x30,
        Key::N => 0x31,
        Key::M => 0x32,
        Key::Comma => 0x33,
        Key::Period => 0x34,
        Key::Slash | Key::Questionmark => 0x35,
        Key::Space => 0x39,
        Key::F1 => 0x3B,
        Key::F2 => 0x3C,
        Key::F3 => 0x3D,
        Key::F4 => 0x3E,
        Key::F5 => 0x3F,
        Key::F6 => 0x40,
        Key::F7 => 0x41,
        Key::F8 => 0x42,
        Key::F9 => 0x43,
        Key::F10 => 0x44,
        Key::F11 => 0x57,
        Key::F12 => 0x58,
        Key::Home => 0xE047,
        Key::ArrowUp => 0xE048,
        Key::PageUp => 0xE049,
        Key::ArrowLeft => 0xE04B,
        Key::ArrowRight => 0xE04D,
        Key::End => 0xE04F,
        Key::ArrowDown => 0xE050,
        Key::PageDown => 0xE051,
        Key::Insert => 0xE052,
        Key::Delete => 0xE053,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_keys() {
        assert_eq!(scancode(Key::W), Some(0x11));
        assert_eq!(scancode(Key::A), Some(0x1E));
        assert_eq!(scancode(Key::S), Some(0x1F));
        assert_eq!(scancode(Key::D), Some(0x20));
        assert_eq!(scancode(Key::Space), Some(0x39));
        assert_eq!(scancode(Key::Escape), Some(0x01));
        assert_eq!(scancode(Key::Num1), Some(0x02));
        assert_eq!(scancode(Key::F12), Some(0x58));
        assert_eq!(scancode(Key::ArrowUp), Some(0xE048));
        assert_eq!(scancode(Key::Copy), None);
    }

    #[test]
    fn every_letter_has_its_own_code() {
        let letters = [
            Key::A,
            Key::B,
            Key::C,
            Key::D,
            Key::E,
            Key::F,
            Key::G,
            Key::H,
            Key::I,
            Key::J,
            Key::K,
            Key::L,
            Key::M,
            Key::N,
            Key::O,
            Key::P,
            Key::Q,
            Key::R,
            Key::S,
            Key::T,
            Key::U,
            Key::V,
            Key::W,
            Key::X,
            Key::Y,
            Key::Z,
        ];
        let mut codes: Vec<u16> = letters.iter().filter_map(|k| scancode(*k)).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), 26);
    }
}

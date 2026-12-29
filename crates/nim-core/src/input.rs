//! Keyboard and mouse input for an instance, sent from the manager to the service
//! and on into the instance's session.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

/// The lock keys' states: `true` is on (its light is lit).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockKeys {
    pub caps: bool,
    pub num: bool,
    pub scroll: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputEvent {
    /// Pointer position in session pixels.
    MouseMove {
        x: u16,
        y: u16,
    },
    /// Pointer movement by an amount, in the PC's mouse counts: sent instead of
    /// `MouseMove` while the session holds its pointer in place (see
    /// `InputSource::set_pointer_held`), as a game's camera does.
    MouseDelta {
        dx: i16,
        dy: i16,
    },
    MouseButton {
        button: MouseButton,
        down: bool,
    },
    /// 120 units are one notch of a wheel.
    Wheel {
        vertical: bool,
        units: i16,
    },
    /// A PC/AT set 1 scancode; extended keys carry the 0xE0 prefix (0xE048 is Up).
    Key {
        scancode: u16,
        down: bool,
    },
    /// Which lock keys are on at the PC. Sent ahead of key presses, so the session
    /// types as the PC would; the presses of the lock keys themselves are not sent.
    LockKeys(LockKeys),
    /// Releases every key and button the session was told is down.
    ReleaseAll,
}

/// Most events in one `Request::Input`.
pub const MAX_INPUT_BATCH: usize = 512;

/// Scancodes the manager sends for modifier keys.
pub const LEFT_SHIFT: u16 = 0x2A;
pub const LEFT_CTRL: u16 = 0x1D;
pub const LEFT_ALT: u16 = 0x38;

/// One wheel notch.
pub const WHEEL_NOTCH: i16 = 120;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_round_trip_as_json() {
        let events = vec![
            InputEvent::MouseMove { x: 10, y: 20 },
            InputEvent::MouseDelta { dx: -3, dy: 7 },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                down: true,
            },
            InputEvent::Wheel {
                vertical: true,
                units: -WHEEL_NOTCH,
            },
            InputEvent::Key {
                scancode: 0xE048,
                down: false,
            },
            InputEvent::LockKeys(LockKeys {
                caps: true,
                num: false,
                scroll: false,
            }),
            InputEvent::ReleaseAll,
        ];
        let json = serde_json::to_string(&events).unwrap();
        assert!(json.contains(r#"{"kind":"mouse_move","x":10,"y":20}"#));
        assert!(json.contains(r#"{"kind":"lock_keys","caps":true,"num":false,"scroll":false}"#));
        let back: Vec<InputEvent> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, events);
    }
}

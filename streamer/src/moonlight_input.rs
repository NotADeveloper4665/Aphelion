//! Bounded stock Moonlight relative-pointer and normalized keyboard messages.
//! This translates wire data only. It does not grant desktop input permission.

use std::fmt;

pub(crate) const KEYBOARD_CHANNEL: u8 = 0x02;
pub(crate) const MOUSE_CHANNEL: u8 = 0x03;
const HEADER_BYTES: usize = 8;
const KEY_DOWN: u32 = 0x03;
const KEY_UP: u32 = 0x04;
const RELATIVE_POINTER_GEN5: u32 = 0x07;
const BUTTON_DOWN_GEN5: u32 = 0x08;
const BUTTON_UP_GEN5: u32 = 0x09;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputEvent {
    Key { evdev: u16, pressed: bool },
    RelativeMotion { dx: i16, dy: i16 },
    PointerButton { evdev: u16, pressed: bool },
}

impl fmt::Debug for InputEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Do not let a diagnostic accidentally log keys or pointer positions.
        f.write_str(match self {
            Self::Key { .. } => "Key",
            Self::RelativeMotion { .. } => "RelativeMotion",
            Self::PointerButton { .. } => "PointerButton",
        })
    }
}

impl InputEvent {
    pub(crate) fn channel(self) -> u8 {
        match self {
            Self::Key { .. } => KEYBOARD_CHANNEL,
            Self::RelativeMotion { .. } | Self::PointerButton { .. } => MOUSE_CHANNEL,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputPacketError {
    Frame,
    Unsupported,
}

pub(crate) fn parse_stock_input(bytes: &[u8]) -> Result<InputEvent, InputPacketError> {
    if bytes.len() < HEADER_BYTES {
        return Err(InputPacketError::Frame);
    }
    let size = u32::from_be_bytes(bytes[..4].try_into().expect("fixed size header"));
    if u32::try_from(bytes.len() - 4).ok() != Some(size) {
        return Err(InputPacketError::Frame);
    }
    let command = u32::from_le_bytes(bytes[4..8].try_into().expect("fixed command header"));
    let payload = &bytes[HEADER_BYTES..];
    match command {
        KEY_DOWN | KEY_UP => {
            let [flags, key_low, key_high, _modifiers, reserved_lo, reserved_hi] = *payload else {
                return Err(InputPacketError::Frame);
            };
            if reserved_lo != 0 || reserved_hi != 0 {
                return Err(InputPacketError::Frame);
            }
            // Accept normalized Windows VK codes (including stock's 0x8000
            // prefix), not Sunshine's separate native/non-normalized namespace.
            if flags != 0 || !matches!(key_high, 0 | 0x80) {
                return Err(InputPacketError::Unsupported);
            }
            let evdev = normalized_vk_to_evdev(key_low).ok_or(InputPacketError::Unsupported)?;
            Ok(InputEvent::Key { evdev, pressed: command == KEY_DOWN })
        }
        RELATIVE_POINTER_GEN5 => {
            let [x_hi, x_lo, y_hi, y_lo] = *payload else { return Err(InputPacketError::Frame); };
            Ok(InputEvent::RelativeMotion {
                dx: i16::from_be_bytes([x_hi, x_lo]), dy: i16::from_be_bytes([y_hi, y_lo]),
            })
        }
        BUTTON_DOWN_GEN5 | BUTTON_UP_GEN5 => {
            let [button] = *payload else { return Err(InputPacketError::Frame); };
            let evdev = match button {
                1 => 0x110, // BTN_LEFT
                2 => 0x112, // BTN_MIDDLE
                3 => 0x111, // BTN_RIGHT
                4 => 0x113, // BTN_SIDE
                5 => 0x114, // BTN_EXTRA
                _ => return Err(InputPacketError::Unsupported),
            };
            Ok(InputEvent::PointerButton { evdev, pressed: command == BUTTON_DOWN_GEN5 })
        }
        _ => Err(InputPacketError::Unsupported),
    }
}

/// Explicit Windows VK to Linux input-event codes. No numeric pass-through.
/// Modifier flags describe the client's state; they never synthesize presses.
fn normalized_vk_to_evdev(vk: u8) -> Option<u16> {
    const LETTERS: [u16; 26] = [30,48,46,32,18,33,34,35,23,36,37,38,50,49,24,25,16,19,31,20,22,47,17,45,21,44];
    const DIGITS: [u16; 10] = [11,2,3,4,5,6,7,8,9,10];
    Some(match vk {
        b'A'..=b'Z' => LETTERS[(vk-b'A') as usize],
        b'0'..=b'9' => DIGITS[(vk-b'0') as usize],
        0x08 => 14, 0x09 => 15, 0x0d => 28, 0x1b => 1, 0x20 => 57, // Backspace, Tab, Enter, Escape, Space
        0x10 | 0xa0 => 42, 0xa1 => 54, // Shift
        0x11 | 0xa2 => 29, 0xa3 => 97, // Ctrl
        0x12 | 0xa4 => 56, 0xa5 => 100, // Alt
        0x5b => 125, 0x5c => 126, // Meta
        0x21 => 104, 0x22 => 109, 0x23 => 107, 0x24 => 102, // Page Up/Down, End, Home
        0x25 => 105, 0x26 => 103, 0x27 => 106, 0x28 => 108, // Arrow keys
        0x2d => 110, 0x2e => 111, // Insert/Delete
        0x70..=0x79 => 59 + (vk - 0x70) as u16,
        0x7a => 87, 0x7b => 88,
        _ => return None,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn stock_input(command: u32, payload: &[u8]) -> Vec<u8> {
        let mut packet = ((4 + payload.len()) as u32).to_be_bytes().to_vec();
        packet.extend_from_slice(&command.to_le_bytes());
        packet.extend_from_slice(payload);
        packet
    }

    #[test]
    fn stock_input_checks_mixed_endian_length_and_explicit_supported_codes() {
        assert_eq!(parse_stock_input(&stock_input(KEY_DOWN, &[0, b'W', 0x80, 1, 0, 0])),
                   Ok(InputEvent::Key { evdev: 17, pressed: true }));
        assert_eq!(parse_stock_input(&stock_input(KEY_UP, &[0, 0xa3, 0x80, 0, 0, 0])),
                   Ok(InputEvent::Key { evdev: 97, pressed: false }));
        assert_eq!(parse_stock_input(&stock_input(RELATIVE_POINTER_GEN5, &[0xff, 0xfe, 0, 7])),
                   Ok(InputEvent::RelativeMotion { dx: -2, dy: 7 }));
        assert_eq!(parse_stock_input(&stock_input(BUTTON_DOWN_GEN5, &[3])),
                   Ok(InputEvent::PointerButton { evdev: 0x111, pressed: true }));
        assert_eq!(parse_stock_input(&stock_input(BUTTON_UP_GEN5, &[2])),
                   Ok(InputEvent::PointerButton { evdev: 0x112, pressed: false }));
        assert_eq!(parse_stock_input(&stock_input(KEY_DOWN, &[1, b'W', 0, 0, 0, 0])), Err(InputPacketError::Unsupported));
        assert_eq!(parse_stock_input(&stock_input(KEY_DOWN, &[0, 0xff, 0x80, 0, 0, 0])), Err(InputPacketError::Unsupported));
        assert_eq!(parse_stock_input(&stock_input(BUTTON_DOWN_GEN5, &[8])), Err(InputPacketError::Unsupported));
        assert_eq!(parse_stock_input(&stock_input(KEY_DOWN, &[0, b'W', 0x80, 0, 0])), Err(InputPacketError::Frame));
        let mut wrong_length = stock_input(RELATIVE_POINTER_GEN5, &[0, 1, 0, 0]);
        wrong_length[3] = 0;
        assert_eq!(parse_stock_input(&wrong_length), Err(InputPacketError::Frame));
        assert_eq!(parse_stock_input(&stock_input(0x17, b"text")), Err(InputPacketError::Unsupported));
    }
}

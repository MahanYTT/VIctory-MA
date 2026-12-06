//! Binding names shared by the runtime and F1 settings import.

pub const FLIGHT_BINDINGS: [&str; 10] = [
    "flight_throttle_up", "flight_throttle_down", "flight_yaw_left", "flight_yaw_right",
    "flight_pitch_down", "flight_pitch_up", "flight_roll_left", "flight_roll_right",
    "flight_fire", "flight_gear",
];

pub const DRAG_BINDINGS: [&str; 2] = ["left_stick_drag", "right_stick_drag"];

/// Parses the virtual-key names accepted by bindings.ini.
pub fn binding_key(name: &str) -> Option<u8> {
    let name = name.trim().to_ascii_uppercase();
    if name.len() == 1 && name.as_bytes()[0].is_ascii_alphanumeric() {
        return Some(name.as_bytes()[0]);
    }
    if let Some(hex) = name.strip_prefix("0X") {
        return u8::from_str_radix(hex, 16)
            .ok()
            .filter(|v| *v > 0 && *v < 255);
    }
    if let Some(fnum) = name.strip_prefix('F').and_then(|s| s.parse::<u8>().ok()).filter(|&n| (1..=12).contains(&n)) {
        return Some(0x70 + fnum - 1);
    }
    if let Some(num) = name.strip_prefix("NUM").or_else(|| name.strip_prefix("NUMPAD")).and_then(|s| s.parse::<u8>().ok()).filter(|&n| n <= 9) {
        return Some(0x60 + num);
    }
    Some(match name.as_str() {
        "MOUSE1" | "LMB" => 1,
        "MOUSE2" | "RMB" => 2,
        "MOUSE3" | "MMB" => 4,
        "MOUSE4" | "XBUTTON1" => 5,
        "MOUSE5" | "XBUTTON2" => 6,
        "WHEELUP" => 0x0E,
        "WHEELDOWN" => 0x0F,
        "NUMADD" => 0x6B,
        "NUMSUBTRACT" => 0x6D,
        "BACKSPACE" | "BACK" => 8,
        "TAB" => 9,
        "ENTER" | "RETURN" => 13,
        "SHIFT" => 16,
        "LSHIFT" | "LEFTSHIFT" | "LEFT_SHIFT" => 0xA0,
        "RSHIFT" | "RIGHTSHIFT" | "RIGHT_SHIFT" => 0xA1,
        "CTRL" | "CONTROL" => 17,
        "LCTRL" | "LEFTCTRL" | "LEFT_CTRL" => 0xA2,
        "RCTRL" | "RIGHTCTRL" | "RIGHT_CTRL" => 0xA3,
        "ALT" => 18,
        "LALT" | "LEFTALT" | "LEFT_ALT" => 0xA4,
        "RALT" | "RIGHTALT" | "RIGHT_ALT" => 0xA5,
        "CAPSLOCK" | "CAPS" => 20,
        "ESC" | "ESCAPE" => 27,
        "SPACE" | "SPACEBAR" => 32,
        "PAGEUP" | "PGUP" => 33,
        "PAGEDOWN" | "PGDN" => 34,
        "END" => 35,
        "HOME" => 36,
        "LEFT" | "ARROW_LEFT" => 37,
        "UP" | "ARROW_UP" => 38,
        "RIGHT" | "ARROW_RIGHT" => 39,
        "DOWN" | "ARROW_DOWN" => 40,
        "INSERT" | "INS" => 45,
        "DELETE" | "DEL" => 46,
        "MINUS" | "-" => 0xBD,
        "EQUALS" | "PLUS" | "=" => 0xBB,
        "COMMA" | "," => 0xBC,
        "PERIOD" | "DOT" | "." => 0xBE,
        "SLASH" | "/" => 0xBF,
        "SEMICOLON" | ";" => 0xBA,
        "LBRACKET" | "[" => 0xDB,
        "RBRACKET" | "]" => 0xDD,
        "BACKSLASH" | "\\" => 0xDC,
        "GRAVE" | "TILDE" | "`" => 0xC0,
        "QUOTE" | "'" => 0xDE,
        _ => return None,
    })
}

// SPDX-License-Identifier: GPL-3.0-only
// Keycode mapping: characters and key names → Linux evdev keycodes.
// Mutter's EIS seat has no TEXT capability (verified on 51.2), so all text
// input goes through raw keycodes with synthesized modifiers.

pub const KEY_LEFTSHIFT: u32 = 42;
pub const KEY_LEFTCTRL: u32 = 29;
pub const KEY_LEFTALT: u32 = 56;
pub const KEY_LEFTSUPER: u32 = 125;

// evdev codes for the ASCII subset (US layout)
const ASCII_MAP: &[(char, u32, bool)] = &[
    // (char, keycode, needs_shift)
    ('a', 30, false), ('b', 48, false), ('c', 46, false), ('d', 32, false),
    ('e', 18, false), ('f', 33, false), ('g', 34, false), ('h', 35, false),
    ('i', 23, false), ('j', 36, false), ('k', 37, false), ('l', 38, false),
    ('m', 50, false), ('n', 49, false), ('o', 24, false), ('p', 25, false),
    ('q', 16, false), ('r', 19, false), ('s', 31, false), ('t', 20, false),
    ('u', 22, false), ('v', 47, false), ('w', 17, false), ('x', 45, false),
    ('y', 21, false), ('z', 44, false),
    ('0', 11, false), ('1', 2, false), ('2', 3, false), ('3', 4, false),
    ('4', 5, false), ('5', 6, false), ('6', 7, false), ('7', 8, false),
    ('8', 9, false), ('9', 10, false),
    (' ', 57, false), ('\n', 28, false), ('\t', 15, false),
    ('-', 12, false), ('=', 13, false), ('[', 26, false), (']', 27, false),
    ('\\', 43, false), (';', 39, false), ('\'', 40, false), ('`', 41, false),
    (',', 51, false), ('.', 52, false), ('/', 53, false),
    // shifted symbols
    ('!', 2, true), ('@', 3, true), ('#', 4, true), ('$', 5, true),
    ('%', 6, true), ('^', 7, true), ('&', 8, true), ('*', 9, true),
    ('(', 10, true), (')', 11, true), ('_', 12, true), ('+', 13, true),
    ('{', 26, true), ('}', 27, true), ('|', 43, true), (':', 39, true),
    ('"', 40, true), ('~', 41, true), ('<', 51, true), ('>', 52, true),
    ('?', 53, true),
];

/// Map a character to (keycode, needs_shift). Uppercase letters are handled
/// by shifting the lowercase entry.
pub fn char_to_keycode(ch: char) -> Option<(u32, bool)> {
    // direct matches (includes shifted symbols and lowercase letters)
    for &(c, code, shift) in ASCII_MAP {
        if c == ch {
            return Some((code, shift));
        }
    }
    // uppercase → lowercase + shift
    let lower = ch.to_ascii_lowercase();
    if lower != ch && lower.is_ascii() {
        for &(c, code, _) in ASCII_MAP {
            if c == lower {
                return Some((code, true));
            }
        }
    }
    None
}

pub fn modifier_keycode(name: &str) -> Option<u32> {
    match name.to_ascii_lowercase().as_str() {
        "shift" => Some(KEY_LEFTSHIFT),
        "ctrl" | "control" => Some(KEY_LEFTCTRL),
        "alt" => Some(KEY_LEFTALT),
        "super" | "meta" | "cmd" => Some(KEY_LEFTSUPER),
        _ => None,
    }
}

/// Named keys for the `combo` command (beyond letters/digits).
pub fn key_name_to_keycode(name: &str) -> Option<u32> {
    let n = name.to_ascii_lowercase();
    // letters and digits
    if n.len() == 1 {
        let ch = n.chars().next().unwrap();
        return char_to_keycode(ch).map(|(code, _)| code);
    }
    Some(match n.as_str() {
        "enter" | "return" => 28,
        "space" => 57,
        "tab" => 15,
        "esc" | "escape" => 1,
        "backspace" => 14,
        "delete" | "del" => 111,
        "home" => 102,
        "end" => 107,
        "pageup" | "pgup" => 104,
        "pagedown" | "pgdn" => 109,
        "up" => 103,
        "down" => 108,
        "left" => 105,
        "right" => 106,
        "insert" => 110,
        "f1" => 59, "f2" => 60, "f3" => 61, "f4" => 62, "f5" => 63,
        "f6" => 64, "f7" => 65, "f8" => 66, "f9" => 67, "f10" => 68,
        "f11" => 87, "f12" => 88,
        _ => return None,
    })
}

/// Parse a button specifier: name (left/right/middle/side/extra) or numeric
/// (0x-prefixed hex, otherwise decimal).
pub fn parse_button(spec: &str) -> Option<u32> {
    match spec.to_ascii_lowercase().as_str() {
        "left" | "btn_left" => Some(0x110),
        "right" | "btn_right" => Some(0x111),
        "middle" | "btn_middle" => Some(0x112),
        "side" | "btn_side" => Some(0x113),
        "extra" | "btn_extra" => Some(0x114),
        _ => {
            if let Some(hex) = spec.strip_prefix("0x").or_else(|| spec.strip_prefix("0X")) {
                u32::from_str_radix(hex, 16).ok()
            } else {
                spec.parse::<u32>().ok()
            }
        }
    }
}

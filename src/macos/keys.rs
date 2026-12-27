//! Keycode, modifier (XKB <-> CGEventFlags), mouse button, and Wayland scroll
//! translation between macOS CoreGraphics and `omacom/reach` wire messages.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use crate::proto::Msg;

/// Brief grace window after `kCGScrollPhaseEnded` before emitting `AxisStop`,
/// so trackpad flick momentum (`kCGMomentumScrollPhaseBegin` arriving ~8ms later)
/// stays a single continuous Wayland gesture rather than splitting into two.
pub const SCROLL_STOP_DEBOUNCE: Duration = Duration::from_millis(25);

/// Tag stamped into `kCGEventSourceUserData` on every event injected by
/// `MacInject` so `MacCapture`'s `CGEventTap` ignores our own synthetic events
/// (`"REACHINJ"`).
pub const SYNTHETIC_EVENT_TAG: i64 = 0x5245_4143_4849_4E4A;

/// Hold all four (left Ctrl, Shift, Alt/Option, Super/Cmd) to pull input back
/// locally on macOS — identical to `wl.rs`.
pub const RELEASE_KEYS: [u32; 4] = [evdev::KEY_LEFTCTRL, evdev::KEY_LEFTSHIFT, evdev::KEY_LEFTALT, evdev::KEY_LEFTMETA];

/// Standard Linux `evdev` mouse button codes expected by `omacom/reach`.
pub mod btn {
    pub const BTN_LEFT: u32 = 0x110;
    pub const BTN_RIGHT: u32 = 0x111;
    pub const BTN_MIDDLE: u32 = 0x112;
    pub const BTN_SIDE: u32 = 0x113;
    pub const BTN_EXTRA: u32 = 0x114;
}

/// Standard XKB modifier bit positions expected by `zwp_virtual_keyboard_v1`
/// and `reach/src/wl.rs`.
#[allow(dead_code)]
pub mod xkb {
    pub const SHIFT: u32 = 1 << 0; // 0x01 depressed
    pub const LOCK: u32 = 1 << 1; // 0x02 locked (Caps Lock)
    pub const CTRL: u32 = 1 << 2; // 0x04 depressed
    pub const MOD1: u32 = 1 << 3; // 0x08 depressed (Alt / Option)
    pub const MOD2: u32 = 1 << 4; // 0x10 locked (Num Lock)
    pub const MOD4: u32 = 1 << 6; // 0x40 depressed (Super / Command)
    pub const MOD5: u32 = 1 << 7; // 0x80 depressed (AltGr)
}

/// CoreGraphics / IOKit modifier bitmasks (`IOLLEvent.h`).
pub mod cg_flags {
    pub const ALPHA_SHIFT: u64 = 0x0001_0000;
    pub const SHIFT: u64 = 0x0002_0000;
    pub const CONTROL: u64 = 0x0004_0000;
    pub const ALTERNATE: u64 = 0x0008_0000;
    pub const COMMAND: u64 = 0x0010_0000;
    pub const NUMERIC_PAD: u64 = 0x0020_0000;
    pub const SECONDARY_FN: u64 = 0x0080_0000;

    pub const DEV_LCTRL: u64 = 0x0000_0001;
    pub const DEV_LSHIFT: u64 = 0x0000_0002;
    pub const DEV_RSHIFT: u64 = 0x0000_0004;
    pub const DEV_LCMD: u64 = 0x0000_0008;
    pub const DEV_RCMD: u64 = 0x0000_0010;
    pub const DEV_LALT: u64 = 0x0000_0020;
    pub const DEV_RALT: u64 = 0x0000_0040;
    pub const DEV_RCTRL: u64 = 0x0000_2000;
}

/// Linux `<linux/input-event-codes.h>` raw evdev keycodes.
#[allow(dead_code)]
pub mod evdev {
    pub const KEY_ESC: u32 = 1;
    pub const KEY_1: u32 = 2;
    pub const KEY_2: u32 = 3;
    pub const KEY_3: u32 = 4;
    pub const KEY_4: u32 = 5;
    pub const KEY_5: u32 = 6;
    pub const KEY_6: u32 = 7;
    pub const KEY_7: u32 = 8;
    pub const KEY_8: u32 = 9;
    pub const KEY_9: u32 = 10;
    pub const KEY_0: u32 = 11;
    pub const KEY_MINUS: u32 = 12;
    pub const KEY_EQUAL: u32 = 13;
    pub const KEY_BACKSPACE: u32 = 14;
    pub const KEY_TAB: u32 = 15;
    pub const KEY_Q: u32 = 16;
    pub const KEY_W: u32 = 17;
    pub const KEY_E: u32 = 18;
    pub const KEY_R: u32 = 19;
    pub const KEY_T: u32 = 20;
    pub const KEY_Y: u32 = 21;
    pub const KEY_U: u32 = 22;
    pub const KEY_I: u32 = 23;
    pub const KEY_O: u32 = 24;
    pub const KEY_P: u32 = 25;
    pub const KEY_LEFTBRACE: u32 = 26;
    pub const KEY_RIGHTBRACE: u32 = 27;
    pub const KEY_ENTER: u32 = 28;
    pub const KEY_LEFTCTRL: u32 = 29;
    pub const KEY_A: u32 = 30;
    pub const KEY_S: u32 = 31;
    pub const KEY_D: u32 = 32;
    pub const KEY_F: u32 = 33;
    pub const KEY_G: u32 = 34;
    pub const KEY_H: u32 = 35;
    pub const KEY_J: u32 = 36;
    pub const KEY_K: u32 = 37;
    pub const KEY_L: u32 = 38;
    pub const KEY_SEMICOLON: u32 = 39;
    pub const KEY_APOSTROPHE: u32 = 40;
    pub const KEY_GRAVE: u32 = 41;
    pub const KEY_LEFTSHIFT: u32 = 42;
    pub const KEY_BACKSLASH: u32 = 43;
    pub const KEY_Z: u32 = 44;
    pub const KEY_X: u32 = 45;
    pub const KEY_C: u32 = 46;
    pub const KEY_V: u32 = 47;
    pub const KEY_B: u32 = 48;
    pub const KEY_N: u32 = 49;
    pub const KEY_M: u32 = 50;
    pub const KEY_COMMA: u32 = 51;
    pub const KEY_DOT: u32 = 52;
    pub const KEY_SLASH: u32 = 53;
    pub const KEY_RIGHTSHIFT: u32 = 54;
    pub const KEY_KPASTERISK: u32 = 55;
    pub const KEY_LEFTALT: u32 = 56;
    pub const KEY_SPACE: u32 = 57;
    pub const KEY_CAPSLOCK: u32 = 58;
    pub const KEY_F1: u32 = 59;
    pub const KEY_F2: u32 = 60;
    pub const KEY_F3: u32 = 61;
    pub const KEY_F4: u32 = 62;
    pub const KEY_F5: u32 = 63;
    pub const KEY_F6: u32 = 64;
    pub const KEY_F7: u32 = 65;
    pub const KEY_F8: u32 = 66;
    pub const KEY_F9: u32 = 67;
    pub const KEY_F10: u32 = 68;
    pub const KEY_NUMLOCK: u32 = 69;
    pub const KEY_SCROLLLOCK: u32 = 70;
    pub const KEY_KP7: u32 = 71;
    pub const KEY_KP8: u32 = 72;
    pub const KEY_KP9: u32 = 73;
    pub const KEY_KPMINUS: u32 = 74;
    pub const KEY_KP4: u32 = 75;
    pub const KEY_KP5: u32 = 76;
    pub const KEY_KP6: u32 = 77;
    pub const KEY_KPPLUS: u32 = 78;
    pub const KEY_KP1: u32 = 79;
    pub const KEY_KP2: u32 = 80;
    pub const KEY_KP3: u32 = 81;
    pub const KEY_KP0: u32 = 82;
    pub const KEY_KPDOT: u32 = 83;
    pub const KEY_102ND: u32 = 86;
    pub const KEY_F11: u32 = 87;
    pub const KEY_F12: u32 = 88;
    pub const KEY_RO: u32 = 89;
    pub const KEY_HENKAN: u32 = 92;
    pub const KEY_KATAKANAHIRAGANA: u32 = 93;
    pub const KEY_MUHENKAN: u32 = 94;
    pub const KEY_KPJPCOMMA: u32 = 95;
    pub const KEY_KPENTER: u32 = 96;
    pub const KEY_RIGHTCTRL: u32 = 97;
    pub const KEY_KPSLASH: u32 = 98;
    pub const KEY_SYSRQ: u32 = 99;
    pub const KEY_RIGHTALT: u32 = 100;
    pub const KEY_HOME: u32 = 102;
    pub const KEY_UP: u32 = 103;
    pub const KEY_PAGEUP: u32 = 104;
    pub const KEY_LEFT: u32 = 105;
    pub const KEY_RIGHT: u32 = 106;
    pub const KEY_END: u32 = 107;
    pub const KEY_DOWN: u32 = 108;
    pub const KEY_PAGEDOWN: u32 = 109;
    pub const KEY_INSERT: u32 = 110;
    pub const KEY_DELETE: u32 = 111;
    pub const KEY_MUTE: u32 = 113;
    pub const KEY_VOLUMEDOWN: u32 = 114;
    pub const KEY_VOLUMEUP: u32 = 115;
    pub const KEY_KPEQUAL: u32 = 117;
    pub const KEY_PAUSE: u32 = 119;
    pub const KEY_KPCOMMA: u32 = 121;
    pub const KEY_YEN: u32 = 124;
    pub const KEY_LEFTMETA: u32 = 125;
    pub const KEY_RIGHTMETA: u32 = 126;
    pub const KEY_COMPOSE: u32 = 127;
    pub const KEY_HELP: u32 = 138;
    pub const KEY_F13: u32 = 183;
    pub const KEY_F14: u32 = 184;
    pub const KEY_F15: u32 = 185;
    pub const KEY_F16: u32 = 186;
    pub const KEY_F17: u32 = 187;
    pub const KEY_F18: u32 = 188;
    pub const KEY_F19: u32 = 189;
    pub const KEY_F20: u32 = 190;
    pub const KEY_FN: u32 = 464;
}

/// macOS Carbon `HIToolbox/Events.h` virtual keycodes (`CGKeyCode`).
#[allow(dead_code)]
pub mod mac_vk {
    pub const KVK_ANSI_A: u16 = 0x00;
    pub const KVK_ANSI_S: u16 = 0x01;
    pub const KVK_ANSI_D: u16 = 0x02;
    pub const KVK_ANSI_F: u16 = 0x03;
    pub const KVK_ANSI_H: u16 = 0x04;
    pub const KVK_ANSI_G: u16 = 0x05;
    pub const KVK_ANSI_Z: u16 = 0x06;
    pub const KVK_ANSI_X: u16 = 0x07;
    pub const KVK_ANSI_C: u16 = 0x08;
    pub const KVK_ANSI_V: u16 = 0x09;
    pub const KVK_ISO_SECTION: u16 = 0x0A;
    pub const KVK_ANSI_B: u16 = 0x0B;
    pub const KVK_ANSI_Q: u16 = 0x0C;
    pub const KVK_ANSI_W: u16 = 0x0D;
    pub const KVK_ANSI_E: u16 = 0x0E;
    pub const KVK_ANSI_R: u16 = 0x0F;
    pub const KVK_ANSI_Y: u16 = 0x10;
    pub const KVK_ANSI_T: u16 = 0x11;
    pub const KVK_ANSI_1: u16 = 0x12;
    pub const KVK_ANSI_2: u16 = 0x13;
    pub const KVK_ANSI_3: u16 = 0x14;
    pub const KVK_ANSI_4: u16 = 0x15;
    pub const KVK_ANSI_6: u16 = 0x16;
    pub const KVK_ANSI_5: u16 = 0x17;
    pub const KVK_ANSI_EQUAL: u16 = 0x18;
    pub const KVK_ANSI_9: u16 = 0x19;
    pub const KVK_ANSI_7: u16 = 0x1A;
    pub const KVK_ANSI_MINUS: u16 = 0x1B;
    pub const KVK_ANSI_8: u16 = 0x1C;
    pub const KVK_ANSI_0: u16 = 0x1D;
    pub const KVK_ANSI_RIGHTBRACKET: u16 = 0x1E;
    pub const KVK_ANSI_O: u16 = 0x1F;
    pub const KVK_ANSI_U: u16 = 0x20;
    pub const KVK_ANSI_LEFTBRACKET: u16 = 0x21;
    pub const KVK_ANSI_I: u16 = 0x22;
    pub const KVK_ANSI_P: u16 = 0x23;
    pub const KVK_RETURN: u16 = 0x24;
    pub const KVK_ANSI_L: u16 = 0x25;
    pub const KVK_ANSI_J: u16 = 0x26;
    pub const KVK_ANSI_QUOTE: u16 = 0x27;
    pub const KVK_ANSI_K: u16 = 0x28;
    pub const KVK_ANSI_SEMICOLON: u16 = 0x29;
    pub const KVK_ANSI_BACKSLASH: u16 = 0x2A;
    pub const KVK_ANSI_COMMA: u16 = 0x2B;
    pub const KVK_ANSI_SLASH: u16 = 0x2C;
    pub const KVK_ANSI_N: u16 = 0x2D;
    pub const KVK_ANSI_M: u16 = 0x2E;
    pub const KVK_ANSI_PERIOD: u16 = 0x2F;
    pub const KVK_TAB: u16 = 0x30;
    pub const KVK_SPACE: u16 = 0x31;
    pub const KVK_ANSI_GRAVE: u16 = 0x32;
    pub const KVK_DELETE: u16 = 0x33;
    pub const KVK_ESCAPE: u16 = 0x35;
    pub const KVK_RIGHT_COMMAND: u16 = 0x36;
    pub const KVK_COMMAND: u16 = 0x37;
    pub const KVK_SHIFT: u16 = 0x38;
    pub const KVK_CAPS_LOCK: u16 = 0x39;
    pub const KVK_OPTION: u16 = 0x3A;
    pub const KVK_CONTROL: u16 = 0x3B;
    pub const KVK_RIGHT_SHIFT: u16 = 0x3C;
    pub const KVK_RIGHT_OPTION: u16 = 0x3D;
    pub const KVK_RIGHT_CONTROL: u16 = 0x3E;
    pub const KVK_FUNCTION: u16 = 0x3F;
    pub const KVK_F17: u16 = 0x40;
    pub const KVK_ANSI_KEYPAD_DECIMAL: u16 = 0x41;
    pub const KVK_ANSI_KEYPAD_MULTIPLY: u16 = 0x43;
    pub const KVK_ANSI_KEYPAD_PLUS: u16 = 0x45;
    pub const KVK_ANSI_KEYPAD_CLEAR: u16 = 0x47;
    pub const KVK_VOLUME_UP: u16 = 0x48;
    pub const KVK_VOLUME_DOWN: u16 = 0x49;
    pub const KVK_MUTE: u16 = 0x4A;
    pub const KVK_ANSI_KEYPAD_DIVIDE: u16 = 0x4B;
    pub const KVK_ANSI_KEYPAD_ENTER: u16 = 0x4C;
    pub const KVK_ANSI_KEYPAD_MINUS: u16 = 0x4E;
    pub const KVK_F18: u16 = 0x4F;
    pub const KVK_F19: u16 = 0x50;
    pub const KVK_ANSI_KEYPAD_EQUALS: u16 = 0x51;
    pub const KVK_ANSI_KEYPAD_0: u16 = 0x52;
    pub const KVK_ANSI_KEYPAD_1: u16 = 0x53;
    pub const KVK_ANSI_KEYPAD_2: u16 = 0x54;
    pub const KVK_ANSI_KEYPAD_3: u16 = 0x55;
    pub const KVK_ANSI_KEYPAD_4: u16 = 0x56;
    pub const KVK_ANSI_KEYPAD_5: u16 = 0x57;
    pub const KVK_ANSI_KEYPAD_6: u16 = 0x58;
    pub const KVK_ANSI_KEYPAD_7: u16 = 0x59;
    pub const KVK_F20: u16 = 0x5A;
    pub const KVK_ANSI_KEYPAD_8: u16 = 0x5B;
    pub const KVK_ANSI_KEYPAD_9: u16 = 0x5C;
    pub const KVK_JIS_YEN: u16 = 0x5D;
    pub const KVK_JIS_UNDERSCORE: u16 = 0x5E;
    pub const KVK_JIS_KEYPAD_COMMA: u16 = 0x5F;
    pub const KVK_F5: u16 = 0x60;
    pub const KVK_F6: u16 = 0x61;
    pub const KVK_F7: u16 = 0x62;
    pub const KVK_F3: u16 = 0x63;
    pub const KVK_F8: u16 = 0x64;
    pub const KVK_F9: u16 = 0x65;
    pub const KVK_JIS_EISU: u16 = 0x66;
    pub const KVK_F11: u16 = 0x67;
    pub const KVK_JIS_KANA: u16 = 0x68;
    pub const KVK_F13: u16 = 0x69;
    pub const KVK_F16: u16 = 0x6A;
    pub const KVK_F14: u16 = 0x6B;
    pub const KVK_F10: u16 = 0x6D;
    pub const KVK_CONTEXTUAL_MENU: u16 = 0x6E;
    pub const KVK_F12: u16 = 0x6F;
    pub const KVK_F15: u16 = 0x71;
    pub const KVK_HELP: u16 = 0x72;
    pub const KVK_HOME: u16 = 0x73;
    pub const KVK_PAGE_UP: u16 = 0x74;
    pub const KVK_FORWARD_DELETE: u16 = 0x75;
    pub const KVK_F4: u16 = 0x76;
    pub const KVK_END: u16 = 0x77;
    pub const KVK_F2: u16 = 0x78;
    pub const KVK_PAGE_DOWN: u16 = 0x79;
    pub const KVK_F1: u16 = 0x7A;
    pub const KVK_LEFT_ARROW: u16 = 0x7B;
    pub const KVK_RIGHT_ARROW: u16 = 0x7C;
    pub const KVK_DOWN_ARROW: u16 = 0x7D;
    pub const KVK_UP_ARROW: u16 = 0x7E;
}

/// Complete bijective table of `(macOS CGKeyCode, Linux evdev keycode)`.
pub const KEY_MAP: &[(u16, u32)] = &[
    // Letters
    (mac_vk::KVK_ANSI_A, evdev::KEY_A),
    (mac_vk::KVK_ANSI_B, evdev::KEY_B),
    (mac_vk::KVK_ANSI_C, evdev::KEY_C),
    (mac_vk::KVK_ANSI_D, evdev::KEY_D),
    (mac_vk::KVK_ANSI_E, evdev::KEY_E),
    (mac_vk::KVK_ANSI_F, evdev::KEY_F),
    (mac_vk::KVK_ANSI_G, evdev::KEY_G),
    (mac_vk::KVK_ANSI_H, evdev::KEY_H),
    (mac_vk::KVK_ANSI_I, evdev::KEY_I),
    (mac_vk::KVK_ANSI_J, evdev::KEY_J),
    (mac_vk::KVK_ANSI_K, evdev::KEY_K),
    (mac_vk::KVK_ANSI_L, evdev::KEY_L),
    (mac_vk::KVK_ANSI_M, evdev::KEY_M),
    (mac_vk::KVK_ANSI_N, evdev::KEY_N),
    (mac_vk::KVK_ANSI_O, evdev::KEY_O),
    (mac_vk::KVK_ANSI_P, evdev::KEY_P),
    (mac_vk::KVK_ANSI_Q, evdev::KEY_Q),
    (mac_vk::KVK_ANSI_R, evdev::KEY_R),
    (mac_vk::KVK_ANSI_S, evdev::KEY_S),
    (mac_vk::KVK_ANSI_T, evdev::KEY_T),
    (mac_vk::KVK_ANSI_U, evdev::KEY_U),
    (mac_vk::KVK_ANSI_V, evdev::KEY_V),
    (mac_vk::KVK_ANSI_W, evdev::KEY_W),
    (mac_vk::KVK_ANSI_X, evdev::KEY_X),
    (mac_vk::KVK_ANSI_Y, evdev::KEY_Y),
    (mac_vk::KVK_ANSI_Z, evdev::KEY_Z),
    // Digits
    (mac_vk::KVK_ANSI_0, evdev::KEY_0),
    (mac_vk::KVK_ANSI_1, evdev::KEY_1),
    (mac_vk::KVK_ANSI_2, evdev::KEY_2),
    (mac_vk::KVK_ANSI_3, evdev::KEY_3),
    (mac_vk::KVK_ANSI_4, evdev::KEY_4),
    (mac_vk::KVK_ANSI_5, evdev::KEY_5),
    (mac_vk::KVK_ANSI_6, evdev::KEY_6),
    (mac_vk::KVK_ANSI_7, evdev::KEY_7),
    (mac_vk::KVK_ANSI_8, evdev::KEY_8),
    (mac_vk::KVK_ANSI_9, evdev::KEY_9),
    // Punctuation & symbols
    (mac_vk::KVK_ANSI_MINUS, evdev::KEY_MINUS),
    (mac_vk::KVK_ANSI_EQUAL, evdev::KEY_EQUAL),
    (mac_vk::KVK_ANSI_LEFTBRACKET, evdev::KEY_LEFTBRACE),
    (mac_vk::KVK_ANSI_RIGHTBRACKET, evdev::KEY_RIGHTBRACE),
    (mac_vk::KVK_ANSI_BACKSLASH, evdev::KEY_BACKSLASH),
    (mac_vk::KVK_ANSI_SEMICOLON, evdev::KEY_SEMICOLON),
    (mac_vk::KVK_ANSI_QUOTE, evdev::KEY_APOSTROPHE),
    (mac_vk::KVK_ANSI_GRAVE, evdev::KEY_GRAVE),
    (mac_vk::KVK_ANSI_COMMA, evdev::KEY_COMMA),
    (mac_vk::KVK_ANSI_PERIOD, evdev::KEY_DOT),
    (mac_vk::KVK_ANSI_SLASH, evdev::KEY_SLASH),
    (mac_vk::KVK_ISO_SECTION, evdev::KEY_102ND),
    // Control & editing
    (mac_vk::KVK_RETURN, evdev::KEY_ENTER),
    (mac_vk::KVK_TAB, evdev::KEY_TAB),
    (mac_vk::KVK_SPACE, evdev::KEY_SPACE),
    (mac_vk::KVK_DELETE, evdev::KEY_BACKSPACE),
    (mac_vk::KVK_ESCAPE, evdev::KEY_ESC),
    (mac_vk::KVK_FORWARD_DELETE, evdev::KEY_DELETE),
    (mac_vk::KVK_HELP, evdev::KEY_INSERT),
    (mac_vk::KVK_HOME, evdev::KEY_HOME),
    (mac_vk::KVK_END, evdev::KEY_END),
    (mac_vk::KVK_PAGE_UP, evdev::KEY_PAGEUP),
    (mac_vk::KVK_PAGE_DOWN, evdev::KEY_PAGEDOWN),
    (mac_vk::KVK_LEFT_ARROW, evdev::KEY_LEFT),
    (mac_vk::KVK_RIGHT_ARROW, evdev::KEY_RIGHT),
    (mac_vk::KVK_DOWN_ARROW, evdev::KEY_DOWN),
    (mac_vk::KVK_UP_ARROW, evdev::KEY_UP),
    (mac_vk::KVK_CONTEXTUAL_MENU, evdev::KEY_COMPOSE),
    // Modifiers
    (mac_vk::KVK_COMMAND, evdev::KEY_LEFTMETA),
    (mac_vk::KVK_RIGHT_COMMAND, evdev::KEY_RIGHTMETA),
    (mac_vk::KVK_SHIFT, evdev::KEY_LEFTSHIFT),
    (mac_vk::KVK_RIGHT_SHIFT, evdev::KEY_RIGHTSHIFT),
    (mac_vk::KVK_CAPS_LOCK, evdev::KEY_CAPSLOCK),
    (mac_vk::KVK_OPTION, evdev::KEY_LEFTALT),
    (mac_vk::KVK_RIGHT_OPTION, evdev::KEY_RIGHTALT),
    (mac_vk::KVK_CONTROL, evdev::KEY_LEFTCTRL),
    (mac_vk::KVK_RIGHT_CONTROL, evdev::KEY_RIGHTCTRL),
    (mac_vk::KVK_FUNCTION, evdev::KEY_FN),
    // Function keys
    (mac_vk::KVK_F1, evdev::KEY_F1),
    (mac_vk::KVK_F2, evdev::KEY_F2),
    (mac_vk::KVK_F3, evdev::KEY_F3),
    (mac_vk::KVK_F4, evdev::KEY_F4),
    (mac_vk::KVK_F5, evdev::KEY_F5),
    (mac_vk::KVK_F6, evdev::KEY_F6),
    (mac_vk::KVK_F7, evdev::KEY_F7),
    (mac_vk::KVK_F8, evdev::KEY_F8),
    (mac_vk::KVK_F9, evdev::KEY_F9),
    (mac_vk::KVK_F10, evdev::KEY_F10),
    (mac_vk::KVK_F11, evdev::KEY_F11),
    (mac_vk::KVK_F12, evdev::KEY_F12),
    (mac_vk::KVK_F13, evdev::KEY_F13),
    (mac_vk::KVK_F14, evdev::KEY_F14),
    (mac_vk::KVK_F15, evdev::KEY_F15),
    (mac_vk::KVK_F16, evdev::KEY_F16),
    (mac_vk::KVK_F17, evdev::KEY_F17),
    (mac_vk::KVK_F18, evdev::KEY_F18),
    (mac_vk::KVK_F19, evdev::KEY_F19),
    (mac_vk::KVK_F20, evdev::KEY_F20),
    // Keypad
    (mac_vk::KVK_ANSI_KEYPAD_0, evdev::KEY_KP0),
    (mac_vk::KVK_ANSI_KEYPAD_1, evdev::KEY_KP1),
    (mac_vk::KVK_ANSI_KEYPAD_2, evdev::KEY_KP2),
    (mac_vk::KVK_ANSI_KEYPAD_3, evdev::KEY_KP3),
    (mac_vk::KVK_ANSI_KEYPAD_4, evdev::KEY_KP4),
    (mac_vk::KVK_ANSI_KEYPAD_5, evdev::KEY_KP5),
    (mac_vk::KVK_ANSI_KEYPAD_6, evdev::KEY_KP6),
    (mac_vk::KVK_ANSI_KEYPAD_7, evdev::KEY_KP7),
    (mac_vk::KVK_ANSI_KEYPAD_8, evdev::KEY_KP8),
    (mac_vk::KVK_ANSI_KEYPAD_9, evdev::KEY_KP9),
    (mac_vk::KVK_ANSI_KEYPAD_DECIMAL, evdev::KEY_KPDOT),
    (mac_vk::KVK_ANSI_KEYPAD_MULTIPLY, evdev::KEY_KPASTERISK),
    (mac_vk::KVK_ANSI_KEYPAD_PLUS, evdev::KEY_KPPLUS),
    (mac_vk::KVK_ANSI_KEYPAD_CLEAR, evdev::KEY_NUMLOCK),
    (mac_vk::KVK_ANSI_KEYPAD_DIVIDE, evdev::KEY_KPSLASH),
    (mac_vk::KVK_ANSI_KEYPAD_ENTER, evdev::KEY_KPENTER),
    (mac_vk::KVK_ANSI_KEYPAD_MINUS, evdev::KEY_KPMINUS),
    (mac_vk::KVK_ANSI_KEYPAD_EQUALS, evdev::KEY_KPEQUAL),
    // Media
    (mac_vk::KVK_VOLUME_UP, evdev::KEY_VOLUMEUP),
    (mac_vk::KVK_VOLUME_DOWN, evdev::KEY_VOLUMEDOWN),
    (mac_vk::KVK_MUTE, evdev::KEY_MUTE),
    // JIS
    (mac_vk::KVK_JIS_YEN, evdev::KEY_YEN),
    (mac_vk::KVK_JIS_UNDERSCORE, evdev::KEY_RO),
    (mac_vk::KVK_JIS_KEYPAD_COMMA, evdev::KEY_KPCOMMA),
    (mac_vk::KVK_JIS_EISU, evdev::KEY_MUHENKAN),
    (mac_vk::KVK_JIS_KANA, evdev::KEY_KATAKANAHIRAGANA),
];

pub fn macos_to_evdev(cg_keycode: u16) -> Option<u32> {
    KEY_MAP.iter().find_map(|&(mac, ev)| (mac == cg_keycode).then_some(ev))
}

pub fn evdev_to_macos(evdev_code: u32) -> Option<u16> {
    if let Some(mac) = KEY_MAP.iter().find_map(|&(mac, ev)| (ev == evdev_code).then_some(mac)) {
        return Some(mac);
    }
    match evdev_code {
        evdev::KEY_HELP => Some(mac_vk::KVK_HELP),
        evdev::KEY_SYSRQ => Some(mac_vk::KVK_F13),
        evdev::KEY_SCROLLLOCK => Some(mac_vk::KVK_F14),
        evdev::KEY_PAUSE => Some(mac_vk::KVK_F15),
        evdev::KEY_KPJPCOMMA => Some(mac_vk::KVK_JIS_KEYPAD_COMMA),
        evdev::KEY_HENKAN => Some(mac_vk::KVK_JIS_KANA),
        _ => None,
    }
}

pub const fn macos_button_to_evdev(button_num: i64) -> u32 {
    match button_num {
        0 => btn::BTN_LEFT,
        1 => btn::BTN_RIGHT,
        2 => btn::BTN_MIDDLE,
        3 => btn::BTN_SIDE,
        4 => btn::BTN_EXTRA,
        other if other >= 0 => btn::BTN_LEFT + (other as u32),
        _ => btn::BTN_LEFT,
    }
}

pub const fn evdev_button_to_macos(evdev_btn: u32) -> i64 {
    match evdev_btn {
        btn::BTN_LEFT => 0,
        btn::BTN_RIGHT => 1,
        btn::BTN_MIDDLE => 2,
        btn::BTN_SIDE => 3,
        btn::BTN_EXTRA => 4,
        other if other >= btn::BTN_LEFT => (other - btn::BTN_LEFT) as i64,
        _ => 0,
    }
}

/// Tracks macOS `flagsChanged` modifier transitions, emits `(evdev_key, pressed)`
/// plus exact XKB `Msg::Modifiers { depressed, latched, locked, group }` state
/// required by `zwp_virtual_keyboard_v1` on Omarchy/Hyprland.
#[derive(Debug, Default, Clone)]
pub struct ModifierCaptureState {
    held: BTreeSet<u32>,
    caps_lock_on: bool,
    caps_lock_seen: bool,
}

impl ModifierCaptureState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.held.clear();
        self.caps_lock_on = false;
        self.caps_lock_seen = false;
    }

    /// Seed modifier state from live `CGEventSourceFlagsState` when capture
    /// begins so modifiers already held while crossing an edge (e.g. Shift)
    /// are preserved immediately on the remote peer.
    pub fn seed_from_flags(&mut self, flags: u64) {
        self.reset();
        let has_dev_shift = (flags & (cg_flags::DEV_LSHIFT | cg_flags::DEV_RSHIFT)) != 0;
        if (flags & cg_flags::DEV_LSHIFT) != 0 || (!has_dev_shift && (flags & cg_flags::SHIFT) != 0) {
            self.held.insert(evdev::KEY_LEFTSHIFT);
        }
        if (flags & cg_flags::DEV_RSHIFT) != 0 {
            self.held.insert(evdev::KEY_RIGHTSHIFT);
        }

        let has_dev_ctrl = (flags & (cg_flags::DEV_LCTRL | cg_flags::DEV_RCTRL)) != 0;
        if (flags & cg_flags::DEV_LCTRL) != 0 || (!has_dev_ctrl && (flags & cg_flags::CONTROL) != 0) {
            self.held.insert(evdev::KEY_LEFTCTRL);
        }
        if (flags & cg_flags::DEV_RCTRL) != 0 {
            self.held.insert(evdev::KEY_RIGHTCTRL);
        }

        let has_dev_alt = (flags & (cg_flags::DEV_LALT | cg_flags::DEV_RALT)) != 0;
        if (flags & cg_flags::DEV_LALT) != 0 || (!has_dev_alt && (flags & cg_flags::ALTERNATE) != 0) {
            self.held.insert(evdev::KEY_LEFTALT);
        }
        if (flags & cg_flags::DEV_RALT) != 0 {
            self.held.insert(evdev::KEY_RIGHTALT);
        }

        let has_dev_cmd = (flags & (cg_flags::DEV_LCMD | cg_flags::DEV_RCMD)) != 0;
        if (flags & cg_flags::DEV_LCMD) != 0 || (!has_dev_cmd && (flags & cg_flags::COMMAND) != 0) {
            self.held.insert(evdev::KEY_LEFTMETA);
        }
        if (flags & cg_flags::DEV_RCMD) != 0 {
            self.held.insert(evdev::KEY_RIGHTMETA);
        }

        if (flags & cg_flags::SECONDARY_FN) != 0 {
            self.held.insert(evdev::KEY_FN);
        }

        self.caps_lock_on = (flags & cg_flags::ALPHA_SHIFT) != 0;
        self.caps_lock_seen = true;
    }

    /// Process a macOS `kCGEventFlagsChanged` event, returning the sequence of
    /// `Msg::Key` + `Msg::Modifiers` frames to send to the remote peer.
    pub fn handle_flags_changed(&mut self, cg_keycode: u16, flags: u64) -> (Vec<(u32, bool)>, Msg) {
        let mut key_events = Vec::new();

        if cg_keycode == mac_vk::KVK_CAPS_LOCK {
            let now_on = (flags & cg_flags::ALPHA_SHIFT) != 0;
            let changed = !self.caps_lock_seen || self.caps_lock_on != now_on;
            self.caps_lock_seen = true;
            self.caps_lock_on = now_on;
            if changed {
                key_events.push((evdev::KEY_CAPSLOCK, true));
                key_events.push((evdev::KEY_CAPSLOCK, false));
            }
            return (key_events, self.xkb_modifiers_msg());
        }

        if let Some((ev_code, is_down)) = Self::decode_modifier(cg_keycode, flags) {
            if is_down {
                if self.held.insert(ev_code) {
                    key_events.push((ev_code, true));
                }
            } else {
                self.held.remove(&ev_code);
                key_events.push((ev_code, false));
            }
        }

        (key_events, self.xkb_modifiers_msg())
    }

    fn decode_modifier(cg_keycode: u16, flags: u64) -> Option<(u32, bool)> {
        let paired = |my_dev: u64, peer_dev: u64, common: u64| -> bool {
            if (flags & (my_dev | peer_dev)) != 0 {
                (flags & my_dev) != 0
            } else {
                (flags & common) != 0
            }
        };

        match cg_keycode {
            mac_vk::KVK_SHIFT => Some((evdev::KEY_LEFTSHIFT, paired(cg_flags::DEV_LSHIFT, cg_flags::DEV_RSHIFT, cg_flags::SHIFT))),
            mac_vk::KVK_RIGHT_SHIFT => Some((evdev::KEY_RIGHTSHIFT, paired(cg_flags::DEV_RSHIFT, cg_flags::DEV_LSHIFT, cg_flags::SHIFT))),
            mac_vk::KVK_CONTROL => Some((evdev::KEY_LEFTCTRL, paired(cg_flags::DEV_LCTRL, cg_flags::DEV_RCTRL, cg_flags::CONTROL))),
            mac_vk::KVK_RIGHT_CONTROL => Some((evdev::KEY_RIGHTCTRL, paired(cg_flags::DEV_RCTRL, cg_flags::DEV_LCTRL, cg_flags::CONTROL))),
            mac_vk::KVK_OPTION => Some((evdev::KEY_LEFTALT, paired(cg_flags::DEV_LALT, cg_flags::DEV_RALT, cg_flags::ALTERNATE))),
            mac_vk::KVK_RIGHT_OPTION => Some((evdev::KEY_RIGHTALT, paired(cg_flags::DEV_RALT, cg_flags::DEV_LALT, cg_flags::ALTERNATE))),
            mac_vk::KVK_COMMAND => Some((evdev::KEY_LEFTMETA, paired(cg_flags::DEV_LCMD, cg_flags::DEV_RCMD, cg_flags::COMMAND))),
            mac_vk::KVK_RIGHT_COMMAND => Some((evdev::KEY_RIGHTMETA, paired(cg_flags::DEV_RCMD, cg_flags::DEV_LCMD, cg_flags::COMMAND))),
            mac_vk::KVK_FUNCTION => Some((evdev::KEY_FN, (flags & cg_flags::SECONDARY_FN) != 0)),
            _ => None,
        }
    }

    pub fn xkb_modifiers_msg(&self) -> Msg {
        let mut depressed = 0u32;
        if self.held.contains(&evdev::KEY_LEFTSHIFT) || self.held.contains(&evdev::KEY_RIGHTSHIFT) {
            depressed |= xkb::SHIFT;
        }
        if self.held.contains(&evdev::KEY_LEFTCTRL) || self.held.contains(&evdev::KEY_RIGHTCTRL) {
            depressed |= xkb::CTRL;
        }
        if self.held.contains(&evdev::KEY_LEFTALT) || self.held.contains(&evdev::KEY_RIGHTALT) {
            depressed |= xkb::MOD1;
        }
        if self.held.contains(&evdev::KEY_LEFTMETA) || self.held.contains(&evdev::KEY_RIGHTMETA) {
            depressed |= xkb::MOD4;
        }
        let locked = if self.caps_lock_on { xkb::LOCK } else { 0 };
        Msg::Modifiers { depressed, latched: 0, locked, group: 0 }
    }

    pub fn is_release_combo_active(&self) -> bool {
        RELEASE_KEYS.iter().all(|k| self.held.contains(k))
    }
}

/// Compute `CGEventFlags` for injected macOS events from currently held evdev
/// keys plus optional remote XKB `depressed`/`locked` bitmasks.
pub fn compute_cg_flags(
    held_keys: &BTreeSet<u32>,
    xkb_depressed: u32,
    xkb_locked: u32,
    current_evdev: Option<u32>,
) -> u64 {
    let mut flags = 0u64;

    if (xkb_locked & xkb::LOCK) != 0 {
        flags |= cg_flags::ALPHA_SHIFT;
    }
    if held_keys.contains(&evdev::KEY_LEFTSHIFT) {
        flags |= cg_flags::SHIFT | cg_flags::DEV_LSHIFT;
    }
    if held_keys.contains(&evdev::KEY_RIGHTSHIFT) {
        flags |= cg_flags::SHIFT | cg_flags::DEV_RSHIFT;
    }
    if (xkb_depressed & xkb::SHIFT) != 0 && (flags & cg_flags::SHIFT) == 0 {
        flags |= cg_flags::SHIFT | cg_flags::DEV_LSHIFT;
    }

    if held_keys.contains(&evdev::KEY_LEFTCTRL) {
        flags |= cg_flags::CONTROL | cg_flags::DEV_LCTRL;
    }
    if held_keys.contains(&evdev::KEY_RIGHTCTRL) {
        flags |= cg_flags::CONTROL | cg_flags::DEV_RCTRL;
    }
    if (xkb_depressed & xkb::CTRL) != 0 && (flags & cg_flags::CONTROL) == 0 {
        flags |= cg_flags::CONTROL | cg_flags::DEV_LCTRL;
    }

    if held_keys.contains(&evdev::KEY_LEFTALT) {
        flags |= cg_flags::ALTERNATE | cg_flags::DEV_LALT;
    }
    if held_keys.contains(&evdev::KEY_RIGHTALT) {
        flags |= cg_flags::ALTERNATE | cg_flags::DEV_RALT;
    }
    if (xkb_depressed & (xkb::MOD1 | xkb::MOD5)) != 0 && (flags & cg_flags::ALTERNATE) == 0 {
        flags |= cg_flags::ALTERNATE | cg_flags::DEV_LALT;
    }

    if held_keys.contains(&evdev::KEY_LEFTMETA) {
        flags |= cg_flags::COMMAND | cg_flags::DEV_LCMD;
    }
    if held_keys.contains(&evdev::KEY_RIGHTMETA) {
        flags |= cg_flags::COMMAND | cg_flags::DEV_RCMD;
    }
    if (xkb_depressed & xkb::MOD4) != 0 && (flags & cg_flags::COMMAND) == 0 {
        flags |= cg_flags::COMMAND | cg_flags::DEV_LCMD;
    }

    if held_keys.contains(&evdev::KEY_FN) {
        flags |= cg_flags::SECONDARY_FN;
    }

    if let Some(code) = current_evdev {
        if is_keypad_evdev(code) {
            flags |= cg_flags::NUMERIC_PAD;
        }
        if is_arrow_evdev(code) {
            flags |= cg_flags::NUMERIC_PAD | cg_flags::SECONDARY_FN;
        }
    }

    flags
}

pub const fn is_keypad_evdev(code: u32) -> bool {
    matches!(
        code,
        evdev::KEY_KP0
            | evdev::KEY_KP1
            | evdev::KEY_KP2
            | evdev::KEY_KP3
            | evdev::KEY_KP4
            | evdev::KEY_KP5
            | evdev::KEY_KP6
            | evdev::KEY_KP7
            | evdev::KEY_KP8
            | evdev::KEY_KP9
            | evdev::KEY_KPDOT
            | evdev::KEY_KPASTERISK
            | evdev::KEY_KPPLUS
            | evdev::KEY_KPSLASH
            | evdev::KEY_KPENTER
            | evdev::KEY_KPMINUS
            | evdev::KEY_KPEQUAL
            | evdev::KEY_KPCOMMA
    )
}

pub const fn is_arrow_evdev(code: u32) -> bool {
    matches!(code, evdev::KEY_LEFT | evdev::KEY_RIGHT | evdev::KEY_UP | evdev::KEY_DOWN)
}

/// Tracks active continuous scroll gesture axes on macOS so `Msg::AxisStop`
/// and `Msg::Frame` are emitted cleanly once per gesture (merging finger lift
/// into subsequent trackpad flick momentum rather than splitting gestures).
#[derive(Debug, Default, Clone)]
pub struct ScrollGestureTracker {
    active_axes: [bool; 2],
    pending_stop_at: Option<Instant>,
}

impl ScrollGestureTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.active_axes = [false; 2];
        self.pending_stop_at = None;
    }

    pub fn next_stop_deadline(&self) -> Option<Instant> {
        self.pending_stop_at
    }

    /// Flush a pending `AxisStop` + `Frame` once the 25ms momentum grace window
    /// has elapsed without momentum starting.
    pub fn flush_pending_stop(&mut self, now: Instant) -> Vec<Msg> {
        let Some(deadline) = self.pending_stop_at else {
            return Vec::new();
        };
        if now < deadline {
            return Vec::new();
        }
        self.pending_stop_at = None;
        self.drain_axis_stops()
    }

    fn drain_axis_stops(&mut self) -> Vec<Msg> {
        let mut out = Vec::new();
        for axis in 0..2u32 {
            if self.active_axes[axis as usize] {
                self.active_axes[axis as usize] = false;
                out.push(Msg::AxisStop { axis });
            }
        }
        if !out.is_empty() {
            out.push(Msg::Frame);
        }
        out
    }

    /// Convert captured macOS CoreGraphics scroll wheel fields (including
    /// gesture/momentum phases) into a complete Reach Wayland axis batch
    /// terminated by `Msg::Frame`.
    ///
    /// Sign conversion (macOS -> Wayland):
    /// - Vertical (`axis = 0`): macOS `+` = UP, Wayland `+` = DOWN -> negate axis 1.
    /// - Horizontal (`axis = 1`): macOS `+` = LEFT, Wayland `+` = RIGHT -> negate axis 2.
    #[allow(clippy::too_many_arguments)]
    pub fn encode(
        &mut self,
        is_continuous: bool,
        point_axis1: i64,
        point_axis2: i64,
        fixed_axis1: f64,
        fixed_axis2: f64,
        line_axis1: i64,
        line_axis2: i64,
        scroll_phase: i64,
        momentum_phase: i64,
        now: Instant,
    ) -> Vec<Msg> {
        let mut out = Vec::new();
        if is_continuous {
            let v_mac = if point_axis1 != 0 { point_axis1 as f32 } else { fixed_axis1 as f32 };
            let h_mac = if point_axis2 != 0 { point_axis2 as f32 } else { fixed_axis2 as f32 };
            let has_v = v_mac.abs() > f32::EPSILON;
            let has_h = h_mac.abs() > f32::EPSILON;

            // Any new motion or momentum phase cancels a pending stop so a flick
            // stays one continuous gesture until momentum ends.
            if has_v || has_h || momentum_phase != crate::macos::ffi::kCGMomentumScrollPhaseNone {
                self.pending_stop_at = None;
            }

            if has_v || has_h {
                out.push(Msg::AxisSource { source: 1 }); // Finger / trackpad smooth pixels
                if has_v {
                    self.active_axes[0] = true;
                    out.push(Msg::Axis { axis: 0, value: -v_mac });
                }
                if has_h {
                    self.active_axes[1] = true;
                    out.push(Msg::Axis { axis: 1, value: -h_mac });
                }
            }

            if scroll_phase == crate::macos::ffi::kCGScrollPhaseCancelled
                || momentum_phase == crate::macos::ffi::kCGMomentumScrollPhaseEnd
            {
                self.pending_stop_at = None;
                for axis in 0..2u32 {
                    if self.active_axes[axis as usize] {
                        self.active_axes[axis as usize] = false;
                        out.push(Msg::AxisStop { axis });
                    }
                }
            } else if scroll_phase == crate::macos::ffi::kCGScrollPhaseEnded
                && momentum_phase == crate::macos::ffi::kCGMomentumScrollPhaseNone
                && (self.active_axes[0] || self.active_axes[1])
            {
                self.pending_stop_at = Some(now + SCROLL_STOP_DEBOUNCE);
            }

            if !out.is_empty() {
                out.push(Msg::Frame);
            }
        } else {
            let v_lines = if fixed_axis1.abs() > f64::EPSILON { fixed_axis1 } else { line_axis1 as f64 };
            let h_lines = if fixed_axis2.abs() > f64::EPSILON { fixed_axis2 } else { line_axis2 as f64 };
            if v_lines.abs() <= f64::EPSILON && h_lines.abs() <= f64::EPSILON {
                return out;
            }
            out.push(Msg::AxisSource { source: 0 }); // Discrete wheel
            if v_lines.abs() > f64::EPSILON {
                let v120 = (-v_lines * 120.0).round() as i32;
                if v120 != 0 {
                    out.push(Msg::AxisValue120 { axis: 0, value120: v120 });
                    out.push(Msg::Axis { axis: 0, value: (v120 as f32 / 120.0) * 15.0 });
                }
            }
            if h_lines.abs() > f64::EPSILON {
                let h120 = (-h_lines * 120.0).round() as i32;
                if h120 != 0 {
                    out.push(Msg::AxisValue120 { axis: 1, value120: h120 });
                    out.push(Msg::Axis { axis: 1, value: (h120 as f32 / 120.0) * 15.0 });
                }
            }
            if out.len() > 1 {
                out.push(Msg::Frame);
            } else {
                out.clear();
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn key_map_is_strictly_bijective() {
        let mut mac_seen = HashSet::new();
        let mut ev_seen = HashSet::new();
        for &(mac, ev) in KEY_MAP {
            assert!(mac_seen.insert(mac), "duplicate macOS keycode: 0x{mac:02X}");
            assert!(ev_seen.insert(ev), "duplicate evdev keycode: {ev}");
            assert_eq!(macos_to_evdev(mac), Some(ev));
            assert_eq!(evdev_to_macos(ev), Some(mac));
        }
    }

    #[test]
    fn flags_changed_emits_xkb_modifiers_and_release_combo() {
        let mut m = ModifierCaptureState::new();

        // Press Left Ctrl -> XKB CTRL (0x04)
        let (evs, mods) = m.handle_flags_changed(mac_vk::KVK_CONTROL, cg_flags::CONTROL | cg_flags::DEV_LCTRL);
        assert_eq!(evs, vec![(evdev::KEY_LEFTCTRL, true)]);
        assert_eq!(mods, Msg::Modifiers { depressed: xkb::CTRL, latched: 0, locked: 0, group: 0 });

        // Press Shift + Option + Cmd -> all 4 release keys active!
        m.handle_flags_changed(
            mac_vk::KVK_SHIFT,
            cg_flags::CONTROL | cg_flags::DEV_LCTRL | cg_flags::SHIFT | cg_flags::DEV_LSHIFT,
        );
        m.handle_flags_changed(
            mac_vk::KVK_OPTION,
            cg_flags::CONTROL
                | cg_flags::DEV_LCTRL
                | cg_flags::SHIFT
                | cg_flags::DEV_LSHIFT
                | cg_flags::ALTERNATE
                | cg_flags::DEV_LALT,
        );
        assert!(!m.is_release_combo_active());
        let (_, mods) = m.handle_flags_changed(
            mac_vk::KVK_COMMAND,
            cg_flags::CONTROL
                | cg_flags::DEV_LCTRL
                | cg_flags::SHIFT
                | cg_flags::DEV_LSHIFT
                | cg_flags::ALTERNATE
                | cg_flags::DEV_LALT
                | cg_flags::COMMAND
                | cg_flags::DEV_LCMD,
        );
        assert!(m.is_release_combo_active());
        assert_eq!(
            mods,
            Msg::Modifiers {
                depressed: xkb::CTRL | xkb::SHIFT | xkb::MOD1 | xkb::MOD4,
                latched: 0,
                locked: 0,
                group: 0,
            }
        );

        // Caps Lock updates `locked` bit (0x02), not `depressed`
        let (caps_evs, caps_mods) = m.handle_flags_changed(mac_vk::KVK_CAPS_LOCK, cg_flags::ALPHA_SHIFT);
        assert_eq!(caps_evs, vec![(evdev::KEY_CAPSLOCK, true), (evdev::KEY_CAPSLOCK, false)]);
        assert!(matches!(caps_mods, Msg::Modifiers { locked, .. } if locked == xkb::LOCK));
    }

    #[test]
    fn scroll_encoding_handles_slow_stop_and_flick_momentum_as_single_gesture() {
        let mut tracker = ScrollGestureTracker::new();
        let t0 = Instant::now();

        // 1. Slow scroll stop (no momentum): Ended arms 25ms pending stop, then flushes AxisStop.
        let msgs = tracker.encode(true, 10, 5, 0.0, 0.0, 0, 0, 2, 0, t0);
        assert_eq!(
            msgs,
            vec![
                Msg::AxisSource { source: 1 },
                Msg::Axis { axis: 0, value: -10.0 },
                Msg::Axis { axis: 1, value: -5.0 },
                Msg::Frame,
            ]
        );
        let on_end = tracker.encode(true, 0, 0, 0.0, 0.0, 0, 0, 4, 0, t0 + Duration::from_millis(5));
        assert!(on_end.is_empty(), "Ended should debounce instead of immediately emitting AxisStop");
        assert!(tracker.next_stop_deadline().is_some());
        assert!(tracker.flush_pending_stop(t0 + Duration::from_millis(15)).is_empty());
        let flushed = tracker.flush_pending_stop(t0 + Duration::from_millis(35));
        assert_eq!(
            flushed,
            vec![Msg::AxisStop { axis: 0 }, Msg::AxisStop { axis: 1 }, Msg::Frame]
        );

        // 2. Trackpad flick with momentum: Ended followed 8ms later by momentum Begin(1)
        //    cancels pending stop so Linux receives ONE continuous gesture!
        let t1 = t0 + Duration::from_millis(100);
        let _ = tracker.encode(true, -12, 0, 0.0, 0.0, 0, 0, 2, 0, t1);
        assert!(tracker.encode(true, 0, 0, 0.0, 0.0, 0, 0, 4, 0, t1 + Duration::from_millis(4)).is_empty());
        let mom_begin = tracker.encode(true, -8, 0, 0.0, 0.0, 0, 0, 0, 1, t1 + Duration::from_millis(12));
        assert_eq!(
            mom_begin,
            vec![Msg::AxisSource { source: 1 }, Msg::Axis { axis: 0, value: 8.0 }, Msg::Frame]
        );
        assert!(tracker.next_stop_deadline().is_none(), "momentum must cancel pending stop");
        let mom_end = tracker.encode(true, 0, 0, 0.0, 0.0, 0, 0, 0, 3, t1 + Duration::from_millis(60));
        assert_eq!(mom_end, vec![Msg::AxisStop { axis: 0 }, Msg::Frame]);

        // 3. Mouse wheel: macOS -1 line (DOWN) -> Wayland value120 = +120, Axis = +15.0
        let msgs = tracker.encode(false, 0, 0, 0.0, 0.0, -1, 0, 0, 0, t1);
        assert_eq!(
            msgs,
            vec![
                Msg::AxisSource { source: 0 },
                Msg::AxisValue120 { axis: 0, value120: 120 },
                Msg::Axis { axis: 0, value: 15.0 },
                Msg::Frame,
            ]
        );
    }

    #[test]
    fn seed_from_flags_preserves_held_shift_and_caps_lock_on_crossing() {
        let mut m = ModifierCaptureState::new();
        m.seed_from_flags(cg_flags::SHIFT | cg_flags::DEV_LSHIFT | cg_flags::ALPHA_SHIFT);
        assert_eq!(
            m.xkb_modifiers_msg(),
            Msg::Modifiers { depressed: xkb::SHIFT, latched: 0, locked: xkb::LOCK, group: 0 }
        );

        // Releasing Shift after crossing properly clears depressed back to 0!
        let (evs, mods) = m.handle_flags_changed(mac_vk::KVK_SHIFT, cg_flags::ALPHA_SHIFT);
        assert_eq!(evs, vec![(evdev::KEY_LEFTSHIFT, false)]);
        assert_eq!(mods, Msg::Modifiers { depressed: 0, latched: 0, locked: xkb::LOCK, group: 0 });
    }

    #[test]
    fn compute_cg_flags_honors_both_held_keys_and_xkb_masks() {
        let held = BTreeSet::new();
        let flags = compute_cg_flags(&held, xkb::MOD4 | xkb::SHIFT, xkb::LOCK, Some(evdev::KEY_LEFT));
        assert_ne!(flags & cg_flags::COMMAND, 0);
        assert_ne!(flags & cg_flags::SHIFT, 0);
        assert_ne!(flags & cg_flags::ALPHA_SHIFT, 0);
        assert_ne!(flags & cg_flags::NUMERIC_PAD, 0);
        assert_ne!(flags & cg_flags::SECONDARY_FN, 0);
    }
}

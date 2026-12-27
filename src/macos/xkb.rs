//! Minimal pure-Rust XKB keymap text parser for translating forwarded Linux
//! keyboard layouts (e.g. German QWERTZ, French AZERTY, multi-layout groups,
//! and `libxkbcommon >= 1.11` numeric `symbols[1]` / `type[1]` syntax) into
//! exact Unicode characters on macOS via `CGEventKeyboardSetUnicodeString`.

use std::collections::HashMap;

/// Parsed XKB keysym classification:
/// - `NoSymbol`: explicitly unset / omitted slot (may fall back per XKB rules)
/// - `Special`: explicit non-printable/dead/unmapped keysym (e.g. `dead_acute`,
///   `dead_diaeresis`, `VoidSymbol`) — MUST NOT fall back to group 0!
/// - `Char(char)`: printable Unicode character
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum KeySym {
    #[default]
    NoSymbol,
    Special,
    Char(char),
}

/// Parsed XKB keymap mapping raw Linux `evdev` keycodes to per-group level
/// tables (`groups[group_idx] = [base, Shift, AltGr, Shift+AltGr]`).
#[derive(Debug, Default, Clone)]
pub struct XkbKeymap {
    levels: HashMap<u32, Vec<[KeySym; 4]>>,
}

impl XkbKeymap {
    /// Parse an XKB text keymap blob (as sent by `wl_keyboard::Event::Keymap`).
    /// Returns `None` if the keymap is empty or contains no usable symbol mappings.
    pub fn parse(raw: &[u8]) -> Option<Self> {
        let trimmed = raw.split(|&b| b == 0).next().unwrap_or(raw);
        let text = std::str::from_utf8(trimmed).ok()?;
        if text.trim().is_empty() {
            return None;
        }

        let keycodes = parse_xkb_keycodes(text);
        if keycodes.is_empty() {
            return None;
        }

        let levels = parse_xkb_symbols(text, &keycodes);
        if levels.is_empty() { None } else { Some(Self { levels }) }
    }

    /// Look up the printable Unicode character for a raw Linux `evdev` keycode
    /// under the active XKB layout `group` and Shift / Caps Lock / AltGr state.
    pub fn lookup(
        &self,
        evdev_code: u32,
        group: u32,
        shift: bool,
        caps_lock: bool,
        altgr: bool,
    ) -> Option<char> {
        let groups = self.levels.get(&evdev_code)?;
        // Only fall back to group 0 when the requested group is not defined
        // for this key (or consists solely of `NoSymbol`). An explicit group
        // containing `Special` (e.g. `dead_acute` in US-International) must NOT
        // fall back to group 0's apostrophe!
        let syms = groups
            .get(group as usize)
            .filter(|g| g.iter().any(|&s| s != KeySym::NoSymbol))
            .or_else(|| groups.first())?;

        let base_idx = if altgr { 2 } else { 0 };
        let base_sym = syms[base_idx];
        let shifted_sym = syms[base_idx + 1];

        let effective_shift = if caps_lock && matches!(base_sym, KeySym::Char(c) if c.is_alphabetic()) {
            shift ^ caps_lock
        } else {
            shift
        };

        let ch = if effective_shift {
            match shifted_sym {
                KeySym::Char(c) => Some(c),
                KeySym::Special => None,
                KeySym::NoSymbol => match base_sym {
                    KeySym::Char(c) => c.to_uppercase().next().or(Some(c)),
                    _ => None,
                },
            }
        } else {
            match base_sym {
                KeySym::Char(c) => Some(c),
                KeySym::Special | KeySym::NoSymbol => None,
            }
        }?;

        (!ch.is_control()).then_some(ch)
    }
}

/// Extract a named top-level `xkb_<section> ... { ... };` block body.
fn extract_section<'a>(text: &'a str, section_kw: &str) -> Option<&'a str> {
    let start = text.find(section_kw)?;
    let rest = &text[start + section_kw.len()..];
    let open = rest.find('{')?;
    let body_start = open + 1;
    let mut depth = 1usize;
    let mut in_quotes = false;
    for (idx, b) in rest[body_start..].bytes().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b'{' if !in_quotes => depth += 1,
            b'}' if !in_quotes => {
                depth -= 1;
                if depth == 0 {
                    return Some(&rest[body_start..body_start + idx]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Parse `<NAME> = <xkb_code>;` entries in `xkb_keycodes`, converting XKB
/// keycodes (`evdev + 8`) to raw Linux `evdev` codes.
fn parse_xkb_keycodes(text: &str) -> HashMap<String, u32> {
    let mut map = HashMap::new();
    let Some(section) = extract_section(text, "xkb_keycodes") else {
        return map;
    };

    // Strip `//` line comments, then split statements by `;` so both multi-line
    // and single-line `xkb_keycodes` blocks parse cleanly.
    let stripped: String = section
        .lines()
        .map(|l| l.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");

    let mut aliases = Vec::new();
    for raw_stmt in stripped.split(';') {
        let stmt = raw_stmt.trim();
        if stmt.is_empty() {
            continue;
        }
        if let Some(rest) = stmt.strip_prefix("alias") {
            aliases.push(rest);
            continue;
        }
        let Some(lt) = stmt.find('<') else { continue };
        let Some(gt_rel) = stmt[lt + 1..].find('>') else { continue };
        let name = &stmt[lt + 1..lt + 1 + gt_rel];
        let after = stmt[lt + 1 + gt_rel + 1..].trim();
        let Some(rhs) = after.strip_prefix('=') else { continue };
        if let Ok(xkb_code) = rhs.trim().parse::<u32>()
            && let Some(evdev_code) = xkb_code.checked_sub(8)
        {
            map.insert(name.to_string(), evdev_code);
        }
    }

    for rest in aliases {
        let mut parts = rest.split('=');
        let (Some(lhs), Some(rhs)) = (parts.next(), parts.next()) else { continue };
        let new_name = lhs.trim().trim_matches(|c| c == '<' || c == '>');
        let old_name = rhs.trim().trim_matches(|c| c == '<' || c == '>');
        if let Some(&ev) = map.get(old_name) {
            map.entry(new_name.to_string()).or_insert(ev);
        }
    }

    map
}

/// Parse `key <NAME> { ... };` blocks in `xkb_symbols` into per-group levels.
fn parse_xkb_symbols(text: &str, keycodes: &HashMap<String, u32>) -> HashMap<u32, Vec<[KeySym; 4]>> {
    let mut out = HashMap::new();
    let Some(section) = extract_section(text, "xkb_symbols") else {
        return out;
    };

    let bytes = section.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let Some(pos) = section[i..].find("key ") else { break };
        let start = i + pos + 4;
        let rest = &section[start..];
        let trimmed = rest.trim_start();
        let leading_ws = rest.len() - trimmed.len();
        if !trimmed.starts_with('<') {
            i = start;
            continue;
        }
        let Some(gt) = trimmed.find('>') else { break };
        let name = &trimmed[1..gt];
        let after_name = &trimmed[gt + 1..];
        let Some(open) = after_name.find('{') else { break };
        let body_start = open + 1;
        let mut depth = 1usize;
        let mut in_quotes = false;
        let mut close = None;
        for (idx, b) in after_name[body_start..].bytes().enumerate() {
            match b {
                b'"' => in_quotes = !in_quotes,
                b'{' if !in_quotes => depth += 1,
                b'}' if !in_quotes => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(body_start + idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(close_idx) = close else { break };
        let body = &after_name[body_start..close_idx];

        if let Some(&evdev_code) = keycodes.get(name) {
            let groups = extract_group_symbols(body);
            if groups.iter().any(|g| g.iter().any(|&s| s != KeySym::NoSymbol)) {
                out.insert(evdev_code, groups);
            }
        }

        i = start + leading_ws + gt + 1 + close_idx + 1;
    }

    out
}

/// Parse a 1-indexed XKB group selector (`Group1`, `group2`, `1`, `2`, ...) into
/// a 0-indexed group slot.
fn parse_group_index(selector: &str) -> Option<usize> {
    let trimmed = selector.trim();
    let digits = trimmed
        .strip_prefix("Group")
        .or_else(|| trimmed.strip_prefix("group"))
        .unwrap_or(trimmed);
    let n = digits.parse::<usize>().ok()?;
    (1..=8).contains(&n).then_some(n - 1)
}

fn parse_keysym(sym: &str) -> KeySym {
    if sym.is_empty() || sym == "NoSymbol" {
        KeySym::NoSymbol
    } else if let Some(ch) = keysym_to_char(sym) {
        KeySym::Char(ch)
    } else {
        KeySym::Special
    }
}

fn parse_symbol_list(inner: &str) -> [KeySym; 4] {
    let mut arr = [KeySym::NoSymbol; 4];
    for (slot, tok) in inner.split(',').take(4).enumerate() {
        arr[slot] = parse_keysym(tok.trim());
    }
    arr
}

/// Extract all layout groups from a `key <NAME> { ... }` body.
///
/// Supports:
/// - Explicit `symbols[GroupN]= [ ... ]` (classic libxkbcommon)
/// - Explicit `symbols[N]= [ ... ]` (`libxkbcommon >= 1.11` numeric groups)
/// - Compact `{ [ a, A ] }` / `{ [ a, A ], [ q, Q ] }` / `{ type= "...", [ a, A ] }`
///
/// Never misparses `type[1]= ...` or `actions[1]= ...` brackets as keysyms.
fn extract_group_symbols(body: &str) -> Vec<[KeySym; 4]> {
    let mut groups: Vec<[KeySym; 4]> = Vec::new();
    let mut saw_explicit_symbols = false;

    // 1. Scan for all explicit `symbols[<group>] = [ ... ]` clauses.
    let lower = body.to_ascii_lowercase();
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find("symbols[") {
        let sym_start = pos + rel;
        // Ensure `symbols[` is a word boundary (not part of another identifier).
        if sym_start > 0 {
            let prev = body.as_bytes()[sym_start - 1];
            if prev.is_ascii_alphanumeric() || prev == b'_' {
                pos = sym_start + 8;
                continue;
            }
        }
        saw_explicit_symbols = true;
        let sel_start = sym_start + 8;
        let Some(sel_end_rel) = body[sel_start..].find(']') else { break };
        let sel_str = &body[sel_start..sel_start + sel_end_rel];
        let after_sel = &body[sel_start + sel_end_rel + 1..];
        let trimmed_eq = after_sel.trim_start();
        let Some(after_eq) = trimmed_eq.strip_prefix('=') else {
            pos = sel_start + sel_end_rel + 1;
            continue;
        };
        let trimmed_open = after_eq.trim_start();
        let Some(after_open) = trimmed_open.strip_prefix('[') else {
            pos = sel_start + sel_end_rel + 1;
            continue;
        };
        let Some(close_rel) = after_open.find(']') else { break };
        let list_inner = &after_open[..close_rel];

        if let Some(group_idx) = parse_group_index(sel_str) {
            if groups.len() <= group_idx {
                groups.resize(group_idx + 1, [KeySym::NoSymbol; 4]);
            }
            groups[group_idx] = parse_symbol_list(list_inner);
        }

        let consumed = (after_open.as_ptr() as usize - body.as_ptr() as usize) + close_rel + 1;
        pos = consumed;
    }

    if saw_explicit_symbols {
        return groups;
    }

    // 2. Compact syntax (no `symbols[...]` clauses): only accept `[ ... ]` blocks
    //    that are NOT subscripted onto an identifier (like `type[1]` or `actions[1]`)
    //    and are not the RHS of `actions=...` / `vmods=...`.
    let bytes = body.as_bytes();
    let mut i = 0usize;
    let mut in_quotes = false;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                in_quotes = !in_quotes;
                i += 1;
            }
            b'[' if !in_quotes => {
                // Skip identifier subscripts such as `type[1]`, `actions[Group1]`, etc.
                let is_subscript = i > 0 && {
                    let prev = bytes[i - 1];
                    prev.is_ascii_alphanumeric() || prev == b'_'
                };
                // Skip `actions = [ ... ]` blocks (e.g., SetMods/LockGroup).
                let before = body[..i].trim_end();
                let is_non_symbol_rhs = before.ends_with('=');
                if let Some(close_rel) = body[i + 1..].find(']') {
                    if !is_subscript && !is_non_symbol_rhs {
                        let inner = &body[i + 1..i + 1 + close_rel];
                        groups.push(parse_symbol_list(inner));
                    }
                    i += close_rel + 2;
                } else {
                    break;
                }
            }
            _ => i += 1,
        }
    }

    groups
}

/// Convert an X11/XKB keysym name into its Unicode `char` if printable.
pub fn keysym_to_char(sym: &str) -> Option<char> {
    if sym.is_empty() || sym == "NoSymbol" || sym == "VoidSymbol" {
        return None;
    }
    // Single ASCII letter or digit (e.g. `a`, `Z`, `5`)
    let mut chars = sym.chars();
    if let (Some(c), None) = (chars.next(), chars.next())
        && c.is_ascii_alphanumeric()
    {
        return Some(c);
    }

    // Explicit Unicode keysyms: `U00FC` or `0x010000fc`
    if let Some(hex) = sym.strip_prefix('U')
        && hex.len() >= 4
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
        && let Ok(cp) = u32::from_str_radix(hex, 16)
    {
        return char::from_u32(cp).filter(|c| !c.is_control());
    }
    if let Some(hex) = sym.strip_prefix("0x").or_else(|| sym.strip_prefix("0X"))
        && let Ok(val) = u32::from_str_radix(hex, 16)
    {
        if (0x0100_0000..=0x0110_FFFF).contains(&val) {
            return char::from_u32(val - 0x0100_0000).filter(|c| !c.is_control());
        }
        // Standard X11 ASCII, Latin-1, and EuroSign hex keysyms emitted by libxkbcommon >= 1.11.
        if (0x0020..=0x007E).contains(&val) || (0x00A0..=0x00FF).contains(&val) || val == 0x20AC {
            return char::from_u32(val);
        }
        return None;
    }

    // Standard X11 printable keysym names (ASCII punctuation + common Latin-1/Euro)
    match sym {
        "space" | "nobreakspace" => Some(' '),
        "exclam" => Some('!'),
        "quotedbl" => Some('"'),
        "numbersign" => Some('#'),
        "dollar" => Some('$'),
        "percent" => Some('%'),
        "ampersand" => Some('&'),
        "apostrophe" | "quoteright" => Some('\''),
        "parenleft" => Some('('),
        "parenright" => Some(')'),
        "asterisk" => Some('*'),
        "plus" => Some('+'),
        "comma" => Some(','),
        "minus" => Some('-'),
        "period" => Some('.'),
        "slash" => Some('/'),
        "colon" => Some(':'),
        "semicolon" => Some(';'),
        "less" => Some('<'),
        "equal" => Some('='),
        "greater" => Some('>'),
        "question" => Some('?'),
        "at" => Some('@'),
        "bracketleft" => Some('['),
        "backslash" => Some('\\'),
        "bracketright" => Some(']'),
        "asciicircum" => Some('^'),
        "underscore" => Some('_'),
        "grave" | "quoteleft" => Some('`'),
        "braceleft" => Some('{'),
        "bar" => Some('|'),
        "braceright" => Some('}'),
        "asciitilde" => Some('~'),
        // Latin-1 / European layouts (German, French, Spanish, Nordic, UK)
        "exclamdown" => Some('¡'),
        "cent" => Some('¢'),
        "sterling" => Some('£'),
        "currency" => Some('¤'),
        "yen" => Some('¥'),
        "brokenbar" => Some('¦'),
        "section" => Some('§'),
        "diaeresis" => Some('¨'),
        "copyright" => Some('©'),
        "ordfeminine" => Some('ª'),
        "guillemotleft" => Some('«'),
        "notsign" => Some('¬'),
        "registered" => Some('®'),
        "macron" => Some('¯'),
        "degree" => Some('°'),
        "plusminus" => Some('±'),
        "twosuperior" => Some('²'),
        "threesuperior" => Some('³'),
        "acute" => Some('´'),
        "mu" => Some('µ'),
        "paragraph" => Some('¶'),
        "periodcentered" => Some('·'),
        "cedilla" => Some('¸'),
        "onesuperior" => Some('¹'),
        "masculine" => Some('º'),
        "guillemotright" => Some('»'),
        "onequarter" => Some('¼'),
        "onehalf" => Some('½'),
        "threequarters" => Some('¾'),
        "questiondown" => Some('¿'),
        "Agrave" => Some('À'),
        "Aacute" => Some('Á'),
        "Acircumflex" => Some('Â'),
        "Atilde" => Some('Ã'),
        "Adiaeresis" => Some('Ä'),
        "Aring" => Some('Å'),
        "AE" => Some('Æ'),
        "Ccedilla" => Some('Ç'),
        "Egrave" => Some('È'),
        "Eacute" => Some('É'),
        "Ecircumflex" => Some('Ê'),
        "Ediaeresis" => Some('Ë'),
        "Igrave" => Some('Ì'),
        "Iacute" => Some('Í'),
        "Icircumflex" => Some('Î'),
        "Idiaeresis" => Some('Ï'),
        "ETH" => Some('Ð'),
        "Ntilde" => Some('Ñ'),
        "Ograve" => Some('Ò'),
        "Oacute" => Some('Ó'),
        "Ocircumflex" => Some('Ô'),
        "Otilde" => Some('Õ'),
        "Odiaeresis" => Some('Ö'),
        "multiply" => Some('×'),
        "Oslash" | "Ooblique" => Some('Ø'),
        "Ugrave" => Some('Ù'),
        "Uacute" => Some('Ú'),
        "Ucircumflex" => Some('Û'),
        "Udiaeresis" => Some('Ü'),
        "Yacute" => Some('Ý'),
        "THORN" => Some('Þ'),
        "ssharp" => Some('ß'),
        "agrave" => Some('à'),
        "aacute" => Some('á'),
        "acircumflex" => Some('â'),
        "atilde" => Some('ã'),
        "adiaeresis" => Some('ä'),
        "aring" => Some('å'),
        "ae" => Some('æ'),
        "ccedilla" => Some('ç'),
        "egrave" => Some('è'),
        "eacute" => Some('é'),
        "ecircumflex" => Some('ê'),
        "ediaeresis" => Some('ë'),
        "igrave" => Some('ì'),
        "iacute" => Some('í'),
        "icircumflex" => Some('î'),
        "idiaeresis" => Some('ï'),
        "eth" => Some('ð'),
        "ntilde" => Some('ñ'),
        "ograve" => Some('ò'),
        "oacute" => Some('ó'),
        "ocircumflex" => Some('ô'),
        "otilde" => Some('õ'),
        "odiaeresis" => Some('ö'),
        "division" => Some('÷'),
        "oslash" | "ooblique" => Some('ø'),
        "ugrave" => Some('ù'),
        "uacute" => Some('ú'),
        "ucircumflex" => Some('û'),
        "udiaeresis" => Some('ü'),
        "yacute" => Some('ý'),
        "thorn" => Some('þ'),
        "ydiaeresis" => Some('ÿ'),
        "EuroSign" => Some('€'),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macos::keys::evdev;

    const GERMAN_QWERTZ_KEYMAP: &str = r#"
xkb_keymap {
    xkb_keycodes "evdev+aliases(qwertz)" {
        <AD01> = 24;
        <AD03> = 26;
        <AD06> = 29;
        <AD11> = 34;
        <AB01> = 52;
    };
    xkb_symbols "pc+de+inet(evdev)" {
        key <AD01> { [ q, Q, at, Greek_OMEGA ] };
        key <AD03> { [ e, E, EuroSign, EuroSign ] };
        key <AD06> {
            type= "FOUR_LEVEL_ALPHABETIC",
            symbols[Group1]= [ z, Z, leftarrow, yen ]
        };
        key <AD11> { [ udiaeresis, Udiaeresis, dead_diaeresis, dead_abovering ] };
        key <AB01> { [ y, Y, guillemotright, U203A ] };
    };
};
"#;

    const LIBXKBCOMMON_1_11_MULTI_LAYOUT: &str = r#"
xkb_keymap {
    xkb_keycodes "evdev+aliases(qwerty)" {
        <AE11> = 20;
        <AD01> = 24;
        <AC01> = 38;
        <SPCE> = 65;
    };
    xkb_symbols "pc+us+fr:2+inet(evdev)" {
        key <AE11> {
            type[1]= "FOUR_LEVEL_PLUS_LOCK",
            symbols[1]= [ ssharp, question, backslash, questiondown, U1E9E ]
        };
        key <AD01> {
            type[1]= "ALPHABETIC",
            type[2]= "ALPHABETIC",
            symbols[1]= [ q, Q ],
            symbols[2]= [ a, A ]
        };
        key <AC01> {
            type[1]= "ALPHABETIC",
            type[2]= "ALPHABETIC",
            symbols[1]= [ a, A ],
            symbols[2]= [ q, Q ]
        };
        key <SPCE> {
            type[1]= "ONE_LEVEL",
            symbols[1]= [ space ]
        };
    };
};
"#;

    #[test]
    fn parses_german_qwertz_layout_and_maps_z_y_umlauts_and_altgr() {
        let km = XkbKeymap::parse(GERMAN_QWERTZ_KEYMAP.as_bytes()).expect("should parse German keymap");

        assert_eq!(km.lookup(evdev::KEY_Y, 0, false, false, false), Some('z'));
        assert_eq!(km.lookup(evdev::KEY_Y, 0, true, false, false), Some('Z'));
        assert_eq!(km.lookup(evdev::KEY_Y, 0, false, true, false), Some('Z'));

        assert_eq!(km.lookup(evdev::KEY_Z, 0, false, false, false), Some('y'));
        assert_eq!(km.lookup(evdev::KEY_Z, 0, true, false, false), Some('Y'));
        assert_eq!(km.lookup(evdev::KEY_Z, 0, true, false, true), Some('\u{203A}'));

        assert_eq!(km.lookup(evdev::KEY_LEFTBRACE, 0, false, false, false), Some('ü'));
        assert_eq!(km.lookup(evdev::KEY_LEFTBRACE, 0, true, false, false), Some('Ü'));

        assert_eq!(km.lookup(evdev::KEY_Q, 0, false, false, true), Some('@'));
        assert_eq!(km.lookup(evdev::KEY_E, 0, false, false, true), Some('€'));
    }

    #[test]
    fn parses_libxkbcommon_1_11_numeric_symbols_and_switches_groups() {
        let km = XkbKeymap::parse(LIBXKBCOMMON_1_11_MULTI_LAYOUT.as_bytes())
            .expect("should parse libxkbcommon >= 1.11 numeric keymap");

        // Must NOT misread `type[1]` as keysym '1'!
        assert_eq!(km.lookup(evdev::KEY_MINUS, 0, false, false, false), Some('ß'));
        assert_eq!(km.lookup(evdev::KEY_MINUS, 0, true, false, false), Some('?'));
        assert_eq!(km.lookup(evdev::KEY_MINUS, 0, false, false, true), Some('\\'));

        // Group 0 = US (`q`/`a`), Group 1 = French AZERTY (`a`/`q`)
        assert_eq!(km.lookup(evdev::KEY_Q, 0, false, false, false), Some('q'));
        assert_eq!(km.lookup(evdev::KEY_A, 0, false, false, false), Some('a'));
        assert_eq!(km.lookup(evdev::KEY_Q, 1, false, false, false), Some('a'));
        assert_eq!(km.lookup(evdev::KEY_Q, 1, true, false, false), Some('A'));
        assert_eq!(km.lookup(evdev::KEY_A, 1, false, false, false), Some('q'));
        assert_eq!(km.lookup(evdev::KEY_A, 1, true, false, false), Some('Q'));

        // Key with only group 0 falls back cleanly when group 1 is active
        assert_eq!(km.lookup(evdev::KEY_SPACE, 1, false, false, false), Some(' '));

        // Real libxkbcommon 1.13.3 ASCII/Latin-1/Euro hex keysyms (`0x31`, `0x21`, `0x26`, `0xb9`, `0xa1`, `0x20ac`)
        assert_eq!(keysym_to_char("0x31"), Some('1'));
        assert_eq!(keysym_to_char("0x21"), Some('!'));
        assert_eq!(keysym_to_char("0x26"), Some('&'));
        assert_eq!(keysym_to_char("0xb9"), Some('¹'));
        assert_eq!(keysym_to_char("0xa1"), Some('¡'));
        assert_eq!(keysym_to_char("0x20ac"), Some('€'));
    }

    #[test]
    fn dead_key_group_does_not_fall_back_to_group_0_apostrophe() {
        let us_plus_intl = r#"
xkb_keymap {
    xkb_keycodes "evdev" {
        <AC11> = 48;
    };
    xkb_symbols "pc+us+us(intl):2" {
        key <AC11> {
            symbols[1]= [ apostrophe, quotedbl ],
            symbols[2]= [ dead_acute, dead_diaeresis ]
        };
    };
};
"#;
        let km = XkbKeymap::parse(us_plus_intl.as_bytes()).expect("should parse US + US-Intl");
        // Group 0 (US): apostrophe and quote
        assert_eq!(km.lookup(evdev::KEY_APOSTROPHE, 0, false, false, false), Some('\''));
        assert_eq!(km.lookup(evdev::KEY_APOSTROPHE, 0, true, false, false), Some('"'));
        // Group 1 (US-Intl): dead_acute / dead_diaeresis -> MUST return None (never group 0's `'`)!
        assert_eq!(km.lookup(evdev::KEY_APOSTROPHE, 1, false, false, false), None);
        assert_eq!(km.lookup(evdev::KEY_APOSTROPHE, 1, true, false, false), None);
    }

    #[test]
    fn empty_keymap_returns_none() {
        assert!(XkbKeymap::parse(b"").is_none());
        assert!(XkbKeymap::parse(b"\0").is_none());
    }
}

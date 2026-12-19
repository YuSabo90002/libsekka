// SPDX-FileCopyrightText: 2026 yuta <yusabo90002@gmail.com>
//
// SPDX-License-Identifier: GPL-3.0-or-later

//! Key normalization and the Windows key mapping
//!
//! Pure functions shared by the key entry points of the C ABI:
//!
//! - `normalize_key` folds a (keysym, modifiers) pair the same way as
//!   fcitx-utils' `Key::normalize()`, so that a conversion trigger key matches
//!   however its case was written (Ctrl+j and Ctrl+J are the same key).
//! - `keysym_from_windows_key` reads a Windows key event (virtual key, scan
//!   code, characters and modifier state) as the X11 keysym and modifier bits
//!   that the rest of libsekka understands. It never calls an OS API: the
//!   caller collects the characters with `ToUnicodeEx` and passes them in.
//! - `keysym_from_ibus_key` reads an IBus key event (keyval, keycode, state)
//!   as the same keysym, modifier bits and release flag that fcitx5-sekka
//!   passes to libsekka for the same key.
//!
//! The modifier bits are fcitx5's: Shift `0x1`, Ctrl `0x4`, Alt `0x8`, Super
//! `0x40`.

/// Shift modifier bit
pub const MOD_SHIFT: u32 = 0x1;
/// Ctrl modifier bit
pub const MOD_CTRL: u32 = 0x4;
/// Alt modifier bit
pub const MOD_ALT: u32 = 0x8;
/// Super modifier bit
pub const MOD_SUPER: u32 = 0x40;

/// Every modifier bit libsekka reads
const MOD_MASK: u32 = MOD_SHIFT | MOD_CTRL | MOD_ALT | MOD_SUPER;

/// ISO_Left_Tab (what Shift+Tab gives under X11 layouts)
const ISO_LEFT_TAB: u32 = 0xFE20;
/// Tab
const TAB: u32 = 0xFF09;
/// Space
const SPACE: u32 = 0x20;

fn is_lower_letter(keysym: u32) -> bool {
    (0x61..=0x7A).contains(&keysym)
}

fn is_upper_letter(keysym: u32) -> bool {
    (0x41..=0x5A).contains(&keysym)
}

/// The modifier bit a lone modifier key stands for (0 for Caps_Lock and other
/// keys that are not one of the four modifiers)
fn own_modifier_bit(keysym: u32) -> u32 {
    match keysym {
        0xFFE1 | 0xFFE2 => MOD_SHIFT, // Shift_L, Shift_R
        0xFFE3 | 0xFFE4 => MOD_CTRL,  // Control_L, Control_R
        0xFFE7..=0xFFEA => MOD_ALT,   // Meta_L, Meta_R, Alt_L, Alt_R
        0xFFEB | 0xFFEC => MOD_SUPER, // Super_L, Super_R
        _ => 0,
    }
}

/// Whether `keysym` is a lone modifier key in fcitx-utils' sense
/// (`Key::isModifier()`): Shift, Control, Meta, Alt, Super and Hyper, left
/// and right
///
/// The key entry point of the C ABI ignores these keys (press and release)
/// without touching any state, as fcitx5-sekka does before calling libsekka.
pub fn is_lone_modifier_key(keysym: u32) -> bool {
    matches!(keysym, 0xFFE1..=0xFFE4 | 0xFFE7..=0xFFEE)
}

/// Whether a non-letter keysym stands for a printable character, so that
/// Shift is already part of it (fcitx-utils drops Shift from such keys)
///
/// Covers ASCII `!`-`~`, Latin-1 0xA0-0xFF, the directly encoded Unicode
/// keysyms (0x01000000 + code point) and the keypad's `*`-`9`
/// (KP_Multiply-KP_9). Space is excluded, like in fcitx-utils, so Shift+Space
/// stays a distinct key.
fn is_character_keysym(keysym: u32) -> bool {
    (0x21..=0x7E).contains(&keysym)
        || (0xA0..=0xFF).contains(&keysym)
        || (keysym & 0xFF00_0000) == 0x0100_0000
        || (0xFFAA..=0xFFB9).contains(&keysym)
}

/// Normalizes a (keysym, modifiers) pair the way fcitx-utils'
/// `Key::normalize()` does, for comparing conversion trigger keys
///
/// - Only the Shift, Ctrl, Alt and Super bits are kept.
/// - ISO_Left_Tab becomes Tab.
/// - A lone modifier key drops its own bit (Control_L with Ctrl is Control_L).
/// - With a modifier other than Shift, a lowercase letter becomes uppercase.
/// - Shift alone with a letter becomes the uppercase letter without Shift.
/// - Shift with a printable non-letter (a symbol, a digit, a keypad digit) is
///   dropped, since the keysym already carries it; Shift+Space keeps it.
///
/// Both sides of a comparison must be normalized: a trigger key written as
/// Ctrl+j and a key event arriving as Ctrl+J both become (`J`, Ctrl).
pub fn normalize_key(keysym: u32, modifiers: u32) -> (u32, u32) {
    let mut sym = if keysym == ISO_LEFT_TAB { TAB } else { keysym };
    let mut states = modifiers & MOD_MASK & !own_modifier_bit(sym);
    if states == 0 {
        return (sym, 0);
    }
    if states != MOD_SHIFT && is_lower_letter(sym) {
        sym -= 0x20;
    }
    if is_lower_letter(sym) || is_upper_letter(sym) {
        if states == MOD_SHIFT {
            if is_lower_letter(sym) {
                sym -= 0x20;
            }
            states = 0;
        }
    } else if (states & MOD_SHIFT) != 0 && sym != SPACE && is_character_keysym(sym) {
        states &= !MOD_SHIFT;
    }
    (sym, states)
}

// ---------------------------------------------------------------------------
// IBus key events
// ---------------------------------------------------------------------------

/// IBUS_MOD4_MASK: the Super key on X11 clients
const IBUS_MOD4_MASK: u32 = 1 << 6;
/// IBUS_SUPER_MASK: the Super key as GTK4 clients send it (without MOD4)
const IBUS_SUPER_MASK: u32 = 1 << 26;
/// IBUS_RELEASE_MASK: the key is released
const IBUS_RELEASE_MASK: u32 = 1 << 30;

/// Reads an IBus key event as the keysym, modifiers and release flag of
/// `sekka_context_handle_key` and `sekka_context_query_key`
///
/// IBus passes the keyval with Shift and Caps Lock already applied by xkb
/// (Ctrl does not change it) and a raw modifier state. The result is the key
/// fcitx5-sekka reads from fcitx5 for the same event: fcitx5's IBus frontend
/// builds `Key(keyval, state)`, and fcitx5-sekka takes Shift from the raw key
/// and Ctrl, Alt and Super from the normalized key.
///
/// # Arguments
/// * `keyval` - the keysym IBus passes
/// * `keycode` - the hardware keycode; not used by the mapping
/// * `state` - the IBus modifier state, including `IBUS_RELEASE_MASK`
///
/// # Rules
/// - The modifiers keep only Shift `0x1` (bit 0), Ctrl `0x4` (bit 2), Alt
///   `0x8` (bit 3) and Super `0x40` (bit 6, MOD4, or bit 26, SUPER). Caps
///   Lock, Num Lock, the mouse buttons, HANDLED, FORWARD, RELEASE and every
///   other bit are dropped.
/// - With Ctrl or Super, a lowercase letter becomes uppercase, so Ctrl+j,
///   Ctrl+Shift+J and Ctrl+J under Caps Lock are all (`J`, ...).
/// - ISO_Left_Tab becomes Tab.
/// - Anything else (Alt alone, Shift alone, no modifier) keeps the keyval.
/// - The release flag is set when `state` has `IBUS_RELEASE_MASK`.
///
/// Returns `None` for keyval 0 (no key).
pub fn keysym_from_ibus_key(keyval: u32, keycode: u32, state: u32) -> Option<(u32, u32, bool)> {
    let _ = keycode;
    if keyval == 0 {
        return None;
    }
    let mut modifiers = state & (MOD_SHIFT | MOD_CTRL | MOD_ALT);
    if state & (IBUS_MOD4_MASK | IBUS_SUPER_MASK) != 0 {
        modifiers |= MOD_SUPER;
    }
    let keysym = if keyval == ISO_LEFT_TAB {
        TAB
    } else if modifiers & (MOD_CTRL | MOD_SUPER) != 0 && is_lower_letter(keyval) {
        keyval - 0x20
    } else {
        keyval
    };
    Some((keysym, modifiers, state & IBUS_RELEASE_MASK != 0))
}

// ---------------------------------------------------------------------------
// Windows virtual keys
// ---------------------------------------------------------------------------

/// VK_PACKET: a character injected by `SendInput` with `KEYEVENTF_UNICODE`
const VK_PACKET: u32 = 0xE7;

/// The keysym of a non-printing Windows virtual key, or `None` when the key is
/// not in the fixed table
///
/// Lone modifier keys are told left from right by the dedicated virtual key
/// (VK_LSHIFT and friends), and for the generic VK_SHIFT/VK_CONTROL/VK_MENU by
/// the scan code (right Shift is 0x36) or the extended flag (right Ctrl and
/// right Alt are extended keys).
fn fixed_keysym(vk: u32, scan_code: u32, extended: bool) -> Option<u32> {
    let keysym = match vk {
        0x08 => 0xFF08,                      // VK_BACK -> BackSpace
        0x09 => 0xFF09,                      // VK_TAB -> Tab
        0x0D => 0xFF0D,                      // VK_RETURN -> Return (the keypad Enter too)
        0x1B => 0xFF1B,                      // VK_ESCAPE -> Escape
        0x21 => 0xFF55,                      // VK_PRIOR -> Prior (Page Up)
        0x22 => 0xFF56,                      // VK_NEXT -> Next (Page Down)
        0x23 => 0xFF57,                      // VK_END -> End
        0x24 => 0xFF50,                      // VK_HOME -> Home
        0x25 => 0xFF51,                      // VK_LEFT -> Left
        0x26 => 0xFF52,                      // VK_UP -> Up
        0x27 => 0xFF53,                      // VK_RIGHT -> Right
        0x28 => 0xFF54,                      // VK_DOWN -> Down
        0x29 => 0xFF60,                      // VK_SELECT -> Select
        0x2A => 0xFF61,                      // VK_PRINT -> Print
        0x2B => 0xFF62,                      // VK_EXECUTE -> Execute
        0x2C => 0xFF61,                      // VK_SNAPSHOT -> Print
        0x2D => 0xFF63,                      // VK_INSERT -> Insert
        0x2E => 0xFFFF,                      // VK_DELETE -> Delete
        0x70..=0x87 => 0xFFBE + (vk - 0x70), // VK_F1-VK_F24 -> F1-F24
        0x10 => {
            // VK_SHIFT: the right Shift has scan code 0x36
            if scan_code == 0x36 {
                0xFFE2
            } else {
                0xFFE1
            }
        }
        0x11 => {
            // VK_CONTROL: the right Ctrl is an extended key
            if extended {
                0xFFE4
            } else {
                0xFFE3
            }
        }
        0x12 => {
            // VK_MENU: the right Alt is an extended key
            if extended {
                0xFFEA
            } else {
                0xFFE9
            }
        }
        0xA0 => 0xFFE1, // VK_LSHIFT -> Shift_L
        0xA1 => 0xFFE2, // VK_RSHIFT -> Shift_R
        0xA2 => 0xFFE3, // VK_LCONTROL -> Control_L
        0xA3 => 0xFFE4, // VK_RCONTROL -> Control_R
        0xA4 => 0xFFE9, // VK_LMENU -> Alt_L
        0xA5 => 0xFFEA, // VK_RMENU -> Alt_R
        0x5B => 0xFFEB, // VK_LWIN -> Super_L
        0x5C => 0xFFEC, // VK_RWIN -> Super_R
        _ => return None,
    };
    Some(keysym)
}

/// Whether the UTF-32 value `ch` is a printable character (not a C0 or C1
/// control character, not DEL, and a valid scalar value)
fn is_printable_char(ch: u32) -> bool {
    ch >= 0x20 && ch != 0x7F && !(0x80..0xA0).contains(&ch) && char::from_u32(ch).is_some()
}

/// The X11 keysym of a printable character: the code point itself for ASCII and
/// Latin-1, `0x01000000 + code point` for the rest
fn keysym_from_char(ch: u32) -> u32 {
    if ch <= 0xFF {
        ch
    } else {
        0x0100_0000 | ch
    }
}

/// Reads a Windows key event as an X11 keysym and fcitx5 modifier bits
///
/// # Arguments
/// * `vk` - the virtual key (the `wParam` of the key event)
/// * `scan_code` - bits 16-23 of the `lParam`
/// * `extended` - bit 24 of the `lParam`
/// * `ch` - the character `ToUnicodeEx` gives with the modifiers as they are
///   (0 when none; for VK_PACKET, the injected character)
/// * `ch_plain` - the character `ToUnicodeEx` gives with Ctrl and Alt released
///   (0 when none)
/// * `modifiers` - Shift `0x1`, Ctrl `0x4`, Alt `0x8`, Super `0x40`
///
/// # Rules, in order
/// 1. VK_PACKET is its character.
/// 2. Non-printing keys come from a fixed table (BackSpace, Tab, Return,
///    Escape, the arrows, Home, End, Prior, Next, Insert, Delete, F1-F24 and
///    the lone modifier keys, left and right). The virtual key's number is
///    never used as a keysym: VK 0x21-0x2E would read as `!`-`.`.
/// 3. With Ctrl or Super, a letter key (VK 0x41-0x5A) is the uppercase letter.
/// 4. With Alt but neither Ctrl nor Super, the key is `ch_plain`, so Alt+f is
///    `f` and Alt+Shift+f is `F` (fcitx5-sekka's raw key).
/// 5. Otherwise a printable `ch` is the key, then a printable `ch_plain` (for
///    Ctrl with a digit or a symbol, where `ch` is empty).
///
/// The modifiers are returned with only those four bits kept. Returns `None`
/// for a key with no keysym.
pub fn keysym_from_windows_key(
    vk: u32,
    scan_code: u32,
    extended: bool,
    ch: u32,
    ch_plain: u32,
    modifiers: u32,
) -> Option<(u32, u32)> {
    let modifiers = modifiers & MOD_MASK;
    if vk == VK_PACKET {
        return is_printable_char(ch).then(|| (keysym_from_char(ch), modifiers));
    }
    if let Some(keysym) = fixed_keysym(vk, scan_code, extended) {
        return Some((keysym, modifiers));
    }
    let ctrl_or_super = (modifiers & (MOD_CTRL | MOD_SUPER)) != 0;
    if ctrl_or_super && (0x41..=0x5A).contains(&vk) {
        return Some((vk, modifiers));
    }
    let alt_only = (modifiers & MOD_ALT) != 0 && !ctrl_or_super;
    if alt_only {
        return is_printable_char(ch_plain).then(|| (keysym_from_char(ch_plain), modifiers));
    }
    if is_printable_char(ch) {
        return Some((keysym_from_char(ch), modifiers));
    }
    if is_printable_char(ch_plain) {
        return Some((keysym_from_char(ch_plain), modifiers));
    }
    None
}

// ---------------------------------------------------------------------------
// Key strings (the way fcitx5 writes a key)
// ---------------------------------------------------------------------------

/// The xkb names `key_from_string` reads, keysym by keysym
///
/// The first name of a keysym is the one fcitx5 writes; later ones are xkb
/// aliases. The letters `a`-`z`, `A`-`Z` and the digits `0`-`9` are not listed:
/// a name of one printable character is that character's keysym.
const KEY_NAMES: &[(&str, u32)] = &[
    // The fixed table of `fixed_keysym`
    ("BackSpace", 0xFF08),
    ("Tab", 0xFF09),
    ("Return", 0xFF0D),
    ("Escape", 0xFF1B),
    ("Home", 0xFF50),
    ("Left", 0xFF51),
    ("Up", 0xFF52),
    ("Right", 0xFF53),
    ("Down", 0xFF54),
    ("Prior", 0xFF55),
    ("Page_Up", 0xFF55),
    ("Next", 0xFF56),
    ("Page_Down", 0xFF56),
    ("End", 0xFF57),
    ("Select", 0xFF60),
    ("Print", 0xFF61),
    ("Execute", 0xFF62),
    ("Insert", 0xFF63),
    ("Delete", 0xFFFF),
    ("F1", 0xFFBE),
    ("F2", 0xFFBF),
    ("F3", 0xFFC0),
    ("F4", 0xFFC1),
    ("F5", 0xFFC2),
    ("F6", 0xFFC3),
    ("F7", 0xFFC4),
    ("F8", 0xFFC5),
    ("F9", 0xFFC6),
    ("F10", 0xFFC7),
    ("F11", 0xFFC8),
    ("F12", 0xFFC9),
    ("F13", 0xFFCA),
    ("F14", 0xFFCB),
    ("F15", 0xFFCC),
    ("F16", 0xFFCD),
    ("F17", 0xFFCE),
    ("F18", 0xFFCF),
    ("F19", 0xFFD0),
    ("F20", 0xFFD1),
    ("F21", 0xFFD2),
    ("F22", 0xFFD3),
    ("F23", 0xFFD4),
    ("F24", 0xFFD5),
    ("Shift_L", 0xFFE1),
    ("Shift_R", 0xFFE2),
    ("Control_L", 0xFFE3),
    ("Control_R", 0xFFE4),
    ("Alt_L", 0xFFE9),
    ("Alt_R", 0xFFEA),
    ("Super_L", 0xFFEB),
    ("Super_R", 0xFFEC),
    // Printable ASCII other than letters and digits
    ("space", 0x20),
    ("exclam", 0x21),
    ("quotedbl", 0x22),
    ("numbersign", 0x23),
    ("dollar", 0x24),
    ("percent", 0x25),
    ("ampersand", 0x26),
    ("apostrophe", 0x27),
    ("quoteright", 0x27),
    ("parenleft", 0x28),
    ("parenright", 0x29),
    ("asterisk", 0x2A),
    ("plus", 0x2B),
    ("comma", 0x2C),
    ("minus", 0x2D),
    ("period", 0x2E),
    ("slash", 0x2F),
    ("colon", 0x3A),
    ("semicolon", 0x3B),
    ("less", 0x3C),
    ("equal", 0x3D),
    ("greater", 0x3E),
    ("question", 0x3F),
    ("at", 0x40),
    ("bracketleft", 0x5B),
    ("backslash", 0x5C),
    ("bracketright", 0x5D),
    ("asciicircum", 0x5E),
    ("underscore", 0x5F),
    ("grave", 0x60),
    ("quoteleft", 0x60),
    ("braceleft", 0x7B),
    ("bar", 0x7C),
    ("braceright", 0x7D),
    ("asciitilde", 0x7E),
    // Latin-1
    ("nobreakspace", 0xA0),
    ("exclamdown", 0xA1),
    ("cent", 0xA2),
    ("sterling", 0xA3),
    ("currency", 0xA4),
    ("yen", 0xA5),
    ("brokenbar", 0xA6),
    ("section", 0xA7),
    ("diaeresis", 0xA8),
    ("copyright", 0xA9),
    ("ordfeminine", 0xAA),
    ("guillemotleft", 0xAB),
    ("guillemetleft", 0xAB),
    ("notsign", 0xAC),
    ("hyphen", 0xAD),
    ("registered", 0xAE),
    ("macron", 0xAF),
    ("degree", 0xB0),
    ("plusminus", 0xB1),
    ("twosuperior", 0xB2),
    ("threesuperior", 0xB3),
    ("acute", 0xB4),
    ("mu", 0xB5),
    ("paragraph", 0xB6),
    ("periodcentered", 0xB7),
    ("cedilla", 0xB8),
    ("onesuperior", 0xB9),
    ("masculine", 0xBA),
    ("ordmasculine", 0xBA),
    ("guillemotright", 0xBB),
    ("guillemetright", 0xBB),
    ("onequarter", 0xBC),
    ("onehalf", 0xBD),
    ("threequarters", 0xBE),
    ("questiondown", 0xBF),
    ("Agrave", 0xC0),
    ("Aacute", 0xC1),
    ("Acircumflex", 0xC2),
    ("Atilde", 0xC3),
    ("Adiaeresis", 0xC4),
    ("Aring", 0xC5),
    ("AE", 0xC6),
    ("Ccedilla", 0xC7),
    ("Egrave", 0xC8),
    ("Eacute", 0xC9),
    ("Ecircumflex", 0xCA),
    ("Ediaeresis", 0xCB),
    ("Igrave", 0xCC),
    ("Iacute", 0xCD),
    ("Icircumflex", 0xCE),
    ("Idiaeresis", 0xCF),
    ("ETH", 0xD0),
    ("Eth", 0xD0),
    ("Ntilde", 0xD1),
    ("Ograve", 0xD2),
    ("Oacute", 0xD3),
    ("Ocircumflex", 0xD4),
    ("Otilde", 0xD5),
    ("Odiaeresis", 0xD6),
    ("multiply", 0xD7),
    ("Oslash", 0xD8),
    ("Ooblique", 0xD8),
    ("Ugrave", 0xD9),
    ("Uacute", 0xDA),
    ("Ucircumflex", 0xDB),
    ("Udiaeresis", 0xDC),
    ("Yacute", 0xDD),
    ("THORN", 0xDE),
    ("Thorn", 0xDE),
    ("ssharp", 0xDF),
    ("agrave", 0xE0),
    ("aacute", 0xE1),
    ("acircumflex", 0xE2),
    ("atilde", 0xE3),
    ("adiaeresis", 0xE4),
    ("aring", 0xE5),
    ("ae", 0xE6),
    ("ccedilla", 0xE7),
    ("egrave", 0xE8),
    ("eacute", 0xE9),
    ("ecircumflex", 0xEA),
    ("ediaeresis", 0xEB),
    ("igrave", 0xEC),
    ("iacute", 0xED),
    ("icircumflex", 0xEE),
    ("idiaeresis", 0xEF),
    ("eth", 0xF0),
    ("ntilde", 0xF1),
    ("ograve", 0xF2),
    ("oacute", 0xF3),
    ("ocircumflex", 0xF4),
    ("otilde", 0xF5),
    ("odiaeresis", 0xF6),
    ("division", 0xF7),
    ("oslash", 0xF8),
    ("ooblique", 0xF8),
    ("ugrave", 0xF9),
    ("uacute", 0xFA),
    ("ucircumflex", 0xFB),
    ("udiaeresis", 0xFC),
    ("yacute", 0xFD),
    ("thorn", 0xFE),
    ("ydiaeresis", 0xFF),
];

/// The first xkb name `key_from_string` reads for `keysym`, or `None` when the
/// keysym has no listed name (letters and digits are read as themselves)
pub fn key_name(keysym: u32) -> Option<&'static str> {
    KEY_NAMES
        .iter()
        .find(|(_, sym)| *sym == keysym)
        .map(|(name, _)| *name)
}

/// The keysym of one key name: a listed xkb name, `U` and the code point in
/// hex (`U3042`, either case of hex digit), or one printable character
fn keysym_from_name(name: &str) -> Option<u32> {
    if let Some((_, sym)) = KEY_NAMES.iter().find(|(n, _)| *n == name) {
        return Some(*sym);
    }
    let mut chars = name.chars();
    let first = chars.next()?;
    if chars.next().is_none() {
        let ch = first as u32;
        return is_printable_char(ch).then(|| keysym_from_char(ch));
    }
    let hex = name.strip_prefix('U')?;
    if hex.len() > 8 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let ch = u32::from_str_radix(hex, 16).ok()?;
    is_printable_char(ch).then(|| keysym_from_char(ch))
}

/// Reads a key written the way fcitx5 writes it (`Control+j`, `semicolon`,
/// `Shift+space`) as a keysym and fcitx5 modifier bits
///
/// The modifiers `Control`, `Alt`, `Shift` and `Super`, each followed by `+`,
/// come before one key name. A key name is an xkb name (`a`, `J`, `semicolon`,
/// `space`, `Return`, `BackSpace`, `F1`, `Prior`, `yen`, ...), one printable
/// character (`;` is `semicolon`) or `U` and a code point in hex (`U3042`).
/// Names and modifiers are case-sensitive (`return` and `control+j` are not
/// read). Every keysym `keysym_from_windows_key` can return has a name.
///
/// The result is as written, not normalized: `Control+J` is (`J`, Ctrl) and
/// `Control+j` is (`j`, Ctrl); `normalize_key` makes them the same key.
///
/// The empty string is "no key", (0, 0). Returns `None` for anything else that
/// cannot be read (`Control+`, `+j`, `Control++`, `Ctrl+j`, an unknown name).
pub fn key_from_string(text: &str) -> Option<(u32, u32)> {
    if text.is_empty() {
        return Some((0, 0));
    }
    let mut parts = text.split('+');
    let name = parts.next_back()?;
    let mut modifiers = 0;
    for part in parts {
        modifiers |= match part {
            "Control" => MOD_CTRL,
            "Alt" => MOD_ALT,
            "Shift" => MOD_SHIFT,
            "Super" => MOD_SUPER,
            _ => return None,
        };
    }
    let keysym = keysym_from_name(name)?;
    Some((keysym, modifiers))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCK: u32 = 1 << 1;
    const MOD2: u32 = 1 << 4;
    const HANDLED: u32 = 1 << 24;
    const FORWARD: u32 = 1 << 25;
    const BUTTON1: u32 = 1 << 8;
    const BUTTON5: u32 = 1 << 12;

    /// A mapped IBus key: (keysym, modifiers, release)
    type Mapped = (u32, u32, bool);

    /// (keyval, state) and the expected mapping
    const IBUS_TABLE: &[((u32, u32), Mapped)] = &[
        // E3: Ctrl with a letter is the same key whatever its case.
        ((0x6A, MOD_CTRL), (0x4A, MOD_CTRL, false)),
        (
            (0x4A, MOD_CTRL | MOD_SHIFT),
            (0x4A, MOD_SHIFT | MOD_CTRL, false),
        ),
        ((0x4A, MOD_CTRL | LOCK), (0x4A, MOD_CTRL, false)),
        ((0x6A, MOD_CTRL | MOD2), (0x4A, MOD_CTRL, false)),
        // Shift alone keeps the keyval.
        ((0x4B, MOD_SHIFT), (0x4B, MOD_SHIFT, false)),
        ((0x6B, MOD_SHIFT), (0x6B, MOD_SHIFT, false)),
        // Super, as MOD4 (X11) or SUPER (GTK4).
        ((0x61, IBUS_MOD4_MASK), (0x41, MOD_SUPER, false)),
        ((0x61, IBUS_SUPER_MASK), (0x41, MOD_SUPER, false)),
        // Alt alone keeps the keyval.
        ((0x64, MOD_ALT), (0x64, MOD_ALT, false)),
        (
            (0x44, MOD_ALT | MOD_SHIFT),
            (0x44, MOD_SHIFT | MOD_ALT, false),
        ),
        // Release.
        ((0x6A, MOD_CTRL | IBUS_RELEASE_MASK), (0x4A, MOD_CTRL, true)),
        ((0x61, IBUS_RELEASE_MASK), (0x61, 0, true)),
        // ISO_Left_Tab is Tab.
        ((ISO_LEFT_TAB, MOD_SHIFT), (TAB, MOD_SHIFT, false)),
        // Non-printing keys are as they are.
        ((0xFF0D, 0), (0xFF0D, 0, false)),
        ((0xFF08, 0), (0xFF08, 0, false)),
        ((0xFF0D, MOD_CTRL), (0xFF0D, MOD_CTRL, false)),
        // Plain letters and digits.
        ((0x61, 0), (0x61, 0, false)),
        ((0x31, MOD_CTRL), (0x31, MOD_CTRL, false)),
        // Other bits are dropped.
        (
            (0x61, HANDLED | FORWARD | BUTTON1 | BUTTON5),
            (0x61, 0, false),
        ),
        (
            (0x6A, MOD_CTRL | HANDLED | FORWARD),
            (0x4A, MOD_CTRL, false),
        ),
        ((0x61, LOCK | MOD2 | (1 << 5) | (1 << 7)), (0x61, 0, false)),
    ];

    #[test]
    fn ibus_key_map_table() {
        for &((keyval, state), expected) in IBUS_TABLE {
            assert_eq!(
                keysym_from_ibus_key(keyval, 0, state),
                Some(expected),
                "keyval {keyval:#X}, state {state:#X}"
            );
        }
    }

    #[test]
    fn ibus_key_map_ignores_the_keycode() {
        for &((keyval, state), expected) in IBUS_TABLE {
            assert_eq!(keysym_from_ibus_key(keyval, 44, state), Some(expected));
        }
    }

    #[test]
    fn ibus_key_map_keyval_zero_is_no_key() {
        assert_eq!(keysym_from_ibus_key(0, 0, 0), None);
        assert_eq!(
            keysym_from_ibus_key(0, 36, MOD_CTRL | IBUS_RELEASE_MASK),
            None
        );
    }

    #[test]
    fn ibus_key_map_modifiers_are_only_the_four_bits() {
        for bit in 0..32 {
            let (_, modifiers, _) = keysym_from_ibus_key(0x61, 0, 1 << bit).unwrap();
            assert_eq!(modifiers & !MOD_MASK, 0, "bit {bit}");
        }
    }

    #[test]
    fn ibus_key_map_ctrl_letters_match_normalize_key() {
        // The mapped Ctrl/Super letters compare equal to their normalized
        // trigger key (Ctrl+j as written in the settings).
        for keyval in 0x61..=0x7A_u32 {
            for state in [MOD_CTRL, MOD_CTRL | LOCK] {
                let (sym, mods, _) = keysym_from_ibus_key(keyval, 0, state).unwrap();
                assert_eq!((sym, mods), normalize_key(keyval, MOD_CTRL));
            }
            let (sym, mods, _) =
                keysym_from_ibus_key(keyval - 0x20, 0, MOD_CTRL | MOD_SHIFT).unwrap();
            assert_eq!(sym, keyval - 0x20);
            assert_eq!(mods, MOD_CTRL | MOD_SHIFT);
        }
    }
}

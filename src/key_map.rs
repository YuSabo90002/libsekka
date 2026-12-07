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

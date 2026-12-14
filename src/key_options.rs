// SPDX-FileCopyrightText: 2026 yuta <yusabo90002@gmail.com>
//
// SPDX-License-Identifier: GPL-3.0-or-later

//! SandS (Space and Shift) and sticky shift (M010)
//!
//! A pure state machine that rewrites key events before they reach the
//! existing key handling. It decides only from the order of presses and
//! releases: it never reads a clock and never uses platform-specific events, so
//! any frontend that passes presses and releases gets the same behavior.
//!
//! - SandS: while an unmodified Space is held, a letter `a`-`z` is read as its
//!   uppercase form. A Space pressed and released without any other key in
//!   between is a plain Space (or the conversion trigger when Space is one of
//!   the trigger keys), delivered on release.
//! - Sticky shift: the configured key makes the next letter uppercase. Pressed
//!   twice it gives the key itself; followed by BackSpace it is cancelled;
//!   followed by any other key it gives the key itself and then that key.
//!
//! Only the letters `a`-`z` get Shift; digits and symbols are never shifted.

/// Shift modifier bit (the same value as fcitx5's `KeyState::Shift`)
pub const MOD_SHIFT: u32 = 0x1;
/// Ctrl modifier bit (the same value as fcitx5's `KeyState::Ctrl`)
const MOD_CTRL: u32 = 0x4;
/// Alt modifier bit (the same value as fcitx5's `KeyState::Alt`)
const MOD_ALT: u32 = 0x8;
/// Super modifier bit (the same value as fcitx5's `KeyState::Super`)
const MOD_SUPER: u32 = 0x40;

/// The X11 keysym of Space
const SPACE_KEYSYM: u32 = 0x20;
/// The X11 keysym of BackSpace
const BACKSPACE_KEYSYM: u32 = 0xFF08;

/// Whether `keysym` is accepted as the sticky shift key
///
/// Accepts printable ASCII from `!` (0x21) to `~` (0x7E) except the digits and
/// letters. Space (0x20) and everything outside that range are rejected.
pub fn is_valid_sticky_keysym(keysym: u32) -> bool {
    (0x21..=0x7E).contains(&keysym) && !(keysym as u8).is_ascii_alphanumeric()
}

/// Whether `keysym` is accepted as the hint key (M012)
///
/// Accepts printable ASCII from `!` (0x21) to `~` (0x7E) except the digits, the
/// letters, `-` (the long vowel mark), `/` (the romaji separator) and `>` (the
/// prefix/suffix marker). 0 (hints off) is not a key and is rejected here.
pub fn is_valid_hint_keysym(keysym: u32) -> bool {
    is_valid_sticky_keysym(keysym) && !matches!(keysym, 0x2D | 0x2F | 0x3E)
}

/// The keys that pick a candidate in the candidate window by default (M013,
/// ddskk's `skk-henkan-show-candidates-keys`)
pub const DEFAULT_SELECTION_KEYS: &str = "asdfjkl";

/// The most keys `is_valid_selection_keys` accepts (one page of candidates)
pub const MAX_SELECTION_KEYS: usize = 10;

/// Whether `keys` is accepted as the keys that pick a candidate (M013)
///
/// Accepts 1 to `MAX_SELECTION_KEYS` characters, each a lowercase ASCII letter
/// (`a`-`z`) or a digit (`0`-`9`), with no character repeated. The order of the
/// characters is the order of the labels, and their number is the page size.
pub fn is_valid_selection_keys(keys: &[u8]) -> bool {
    (1..=MAX_SELECTION_KEYS).contains(&keys.len())
        && keys
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && keys.iter().enumerate().all(|(i, b)| !keys[..i].contains(b))
}

/// Whether `byte` may be one of the keys that pick a candidate, symbols
/// included
///
/// A lowercase ASCII letter (`a`-`z`), a digit (`0`-`9`), or a printable ASCII
/// symbol from `!` (0x21) to `~` (0x7E) that is neither a letter nor a digit.
/// Uppercase letters, Space and everything outside printable ASCII are not.
fn is_selection_key_byte(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit() || is_valid_sticky_keysym(u32::from(byte))
}

/// Whether `keys` is accepted as the keys that pick a candidate, symbols
/// included (`sekka_context_set_selection_keys_v2`)
///
/// Accepts 1 to `MAX_SELECTION_KEYS` characters, each a lowercase ASCII letter
/// (`a`-`z`), a digit (`0`-`9`) or a printable ASCII symbol (0x21 to 0x7E other
/// than a letter or a digit), with no character repeated. Uppercase letters,
/// Space and non-ASCII bytes are rejected. The order of the characters is the
/// order of the labels, and their number is the page size. Every value
/// `is_valid_selection_keys` accepts is accepted here too.
pub fn is_valid_selection_keys_with_symbols(keys: &[u8]) -> bool {
    (1..=MAX_SELECTION_KEYS).contains(&keys.len())
        && keys.iter().all(|&b| is_selection_key_byte(b))
        && keys.iter().enumerate().all(|(i, b)| !keys[..i].contains(b))
}

/// The options set by the frontend
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyOptions {
    /// Whether SandS is enabled
    pub sands_enabled: bool,
    /// The sticky shift key's keysym, or 0 when sticky shift is disabled
    pub sticky_keysym: u32,
    /// Whether an unmodified Space is one of the conversion trigger keys
    pub space_is_trigger: bool,
}

/// What the caller does with a key press after rewriting
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressAction {
    /// Process this key with the existing handling. When `sticky` is set, first
    /// process that sticky key as an ordinary press (it is typed as itself).
    Process {
        /// The sticky key to type before this key, if any
        sticky: Option<u32>,
        /// The (possibly uppercased) keysym
        keysym: u32,
        /// The modifiers, with Shift removed
        modifiers: u32,
    },
    /// Consume the press and do nothing else (a held Space, its auto-repeat, a
    /// pending sticky key, or BackSpace cancelling a pending sticky key)
    Consume,
}

/// What the caller does with a key release
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseAction {
    /// Not consumed; nothing changes
    Ignore,
    /// Consumed; nothing else happens (the release of a Space used as Shift)
    Consume,
    /// The release of a Space that was pressed alone: type the sticky key first
    /// when `sticky` is set, then run the trigger (`trigger`) or an unmodified
    /// Space press
    SpaceTap {
        /// The sticky key to type before the Space, if any
        sticky: Option<u32>,
        /// Whether the Space acts as the conversion trigger
        trigger: bool,
    },
}

/// The SandS and sticky shift state of one input context
#[derive(Debug, Clone, Default)]
pub struct KeyState {
    options: KeyOptions,
    /// An unmodified Space press has been seen and its release has not
    space_held: bool,
    /// Another key was pressed while the Space was held
    space_used: bool,
    /// The sticky key was pressed and the next key has not arrived yet
    sticky_pending: bool,
}

impl KeyState {
    /// Creates a state with both features disabled
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the options and drops the held Space and the pending sticky key
    ///
    /// Returns false when `sticky_keysym` is neither 0 nor a valid sticky key;
    /// sticky shift is then disabled while the other options still apply.
    pub fn set_options(
        &mut self,
        sands_enabled: bool,
        sticky_keysym: u32,
        space_is_trigger: bool,
    ) -> bool {
        let valid = sticky_keysym == 0 || is_valid_sticky_keysym(sticky_keysym);
        self.options = KeyOptions {
            sands_enabled,
            sticky_keysym: if valid { sticky_keysym } else { 0 },
            space_is_trigger,
        };
        self.clear();
        valid
    }

    /// Changes only whether an unmodified Space is a conversion trigger key
    ///
    /// SandS, the sticky shift key, a held Space and a pending sticky key stay
    /// as they are; the new value applies from the next Space release.
    pub fn set_space_is_trigger(&mut self, space_is_trigger: bool) {
        self.options.space_is_trigger = space_is_trigger;
    }

    /// Changes only whether SandS is enabled, and drops the held Space and the
    /// pending sticky key
    ///
    /// The sticky shift key and whether Space is a trigger key stay as they are.
    pub fn set_sands(&mut self, sands_enabled: bool) {
        self.options.sands_enabled = sands_enabled;
        self.clear();
    }

    /// Changes only the sticky shift key, and drops the held Space and the
    /// pending sticky key
    ///
    /// Returns false when `sticky_keysym` is neither 0 nor a valid sticky key;
    /// sticky shift is then disabled. SandS and whether Space is a trigger key
    /// stay as they are.
    pub fn set_sticky_keysym(&mut self, sticky_keysym: u32) -> bool {
        let valid = sticky_keysym == 0 || is_valid_sticky_keysym(sticky_keysym);
        self.options.sticky_keysym = if valid { sticky_keysym } else { 0 };
        self.clear();
        valid
    }

    /// The current options
    pub fn options(&self) -> KeyOptions {
        self.options
    }

    /// Whether both SandS and sticky shift are disabled
    pub fn is_inactive(&self) -> bool {
        !self.options.sands_enabled && self.options.sticky_keysym == 0
    }

    /// Drops the held Space and the pending sticky key (reset, focus loss)
    pub fn clear(&mut self) {
        self.space_held = false;
        self.space_used = false;
        self.sticky_pending = false;
    }

    /// Lets a press be handled without rewriting, as a candidate window
    /// selection key that comes before SandS and sticky shift
    ///
    /// A held Space counts as used (its release types nothing), and a pending
    /// sticky key is dropped without being typed. SandS and the sticky shift
    /// key otherwise stay as they are.
    pub fn yield_to_selection(&mut self) {
        if self.space_held {
            self.space_used = true;
        }
        self.sticky_pending = false;
    }

    /// The character of the pending sticky key, shown in the preedit
    pub fn pending_sticky_char(&self) -> Option<char> {
        if self.sticky_pending {
            Some(self.options.sticky_keysym as u8 as char)
        } else {
            None
        }
    }

    /// Rewrites a key press (lone modifier keys must not be passed here)
    pub fn press(&mut self, keysym: u32, modifiers: u32) -> PressAction {
        let shift = (modifiers & MOD_SHIFT) != 0;
        let modifiers = modifiers & !MOD_SHIFT;
        let plain = (modifiers & (MOD_CTRL | MOD_ALT | MOD_SUPER)) == 0;

        if self.options.sands_enabled && keysym == SPACE_KEYSYM && plain && !shift {
            // A first press starts holding; an auto-repeat press is swallowed.
            if !self.space_held {
                self.space_held = true;
                self.space_used = false;
            }
            return PressAction::Consume;
        }

        let mut keysym = keysym;
        if self.space_held {
            self.space_used = true;
            if plain && keysym_is_lower_letter(keysym) {
                keysym = to_upper(keysym);
            }
        }

        let sticky_key = self.options.sticky_keysym;
        if sticky_key == 0 {
            return PressAction::Process {
                sticky: None,
                keysym,
                modifiers,
            };
        }

        if !self.sticky_pending {
            if plain && keysym == sticky_key {
                self.sticky_pending = true;
                return PressAction::Consume;
            }
            return PressAction::Process {
                sticky: None,
                keysym,
                modifiers,
            };
        }

        self.sticky_pending = false;
        if plain && keysym == sticky_key {
            // Pressed twice: the key itself, once.
            return PressAction::Process {
                sticky: None,
                keysym,
                modifiers,
            };
        }
        if plain && (keysym_is_lower_letter(keysym) || keysym_is_upper_letter(keysym)) {
            return PressAction::Process {
                sticky: None,
                keysym: to_upper(keysym),
                modifiers,
            };
        }
        if plain && keysym == BACKSPACE_KEYSYM {
            return PressAction::Consume;
        }
        PressAction::Process {
            sticky: Some(sticky_key),
            keysym,
            modifiers,
        }
    }

    /// Interprets a key release
    pub fn release(&mut self, keysym: u32) -> ReleaseAction {
        if keysym != SPACE_KEYSYM || !self.space_held {
            return ReleaseAction::Ignore;
        }
        self.space_held = false;
        if self.space_used {
            self.space_used = false;
            return ReleaseAction::Consume;
        }
        ReleaseAction::SpaceTap {
            sticky: self.take_sticky(),
            trigger: self.options.space_is_trigger,
        }
    }

    /// Prepares a conversion trigger: a held Space counts as used, and the
    /// pending sticky key (if any) is returned so the caller types it first
    pub fn trigger(&mut self) -> Option<u32> {
        if self.space_held {
            self.space_used = true;
        }
        self.take_sticky()
    }

    fn take_sticky(&mut self) -> Option<u32> {
        if self.sticky_pending {
            self.sticky_pending = false;
            Some(self.options.sticky_keysym)
        } else {
            None
        }
    }
}

fn keysym_is_lower_letter(keysym: u32) -> bool {
    (0x61..=0x7A).contains(&keysym)
}

fn keysym_is_upper_letter(keysym: u32) -> bool {
    (0x41..=0x5A).contains(&keysym)
}

fn to_upper(keysym: u32) -> u32 {
    if keysym_is_lower_letter(keysym) {
        keysym - 0x20
    } else {
        keysym
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEMI: u32 = b';' as u32;

    #[test]
    fn selection_keys_accept_lowercase_letters_and_digits_without_repeats() {
        assert!(is_valid_selection_keys(DEFAULT_SELECTION_KEYS.as_bytes()));
        assert!(is_valid_selection_keys(b"1234567890"));
        assert!(is_valid_selection_keys(b"a"));
        assert!(!is_valid_selection_keys(b""));
        assert!(!is_valid_selection_keys(b"abcdefghijk"));
        assert!(!is_valid_selection_keys(b"Asdf"));
        assert!(!is_valid_selection_keys(b"as;d"));
        assert!(!is_valid_selection_keys(b"asda"));
        assert!(!is_valid_selection_keys(b"as df"));
    }

    #[test]
    fn selection_keys_with_symbols_accept_letters_digits_and_symbols() {
        for keys in [
            &b"asdfjkl"[..],
            b"1234567890",
            b"aoeuhtns",
            b"asdfjkl;",
            b"a",
            b";",
            b"!\"#$%&'()*",
            b"+,-./:<=>?",
            b"@[\\]^_`{|}",
            b"~",
        ] {
            assert!(is_valid_selection_keys_with_symbols(keys), "{:?}", keys);
        }
        for keys in [
            &b""[..],
            b"abcdefghijk",
            b"Asdf",
            b"asdA",
            b"as df",
            b" ",
            b"asda",
            b";;",
            b"as\td",
            b"as\x7f",
            "あい".as_bytes(),
            b"a\xe9",
        ] {
            assert!(!is_valid_selection_keys_with_symbols(keys), "{:?}", keys);
        }
    }

    #[test]
    fn every_old_selection_keys_value_is_accepted_with_symbols() {
        for b in 0u8..=0xFF {
            let keys = [b];
            if is_valid_selection_keys(&keys) {
                assert!(is_valid_selection_keys_with_symbols(&keys), "{b:#x}");
            }
            let symbol = (0x21..=0x7E).contains(&b) && !b.is_ascii_alphanumeric();
            let expected = b.is_ascii_lowercase() || b.is_ascii_digit() || symbol;
            assert_eq!(
                is_valid_selection_keys_with_symbols(&keys),
                expected,
                "{b:#x}"
            );
        }
    }

    fn process(keysym: u32) -> PressAction {
        PressAction::Process {
            sticky: None,
            keysym,
            modifiers: 0,
        }
    }

    fn sands() -> KeyState {
        let mut s = KeyState::new();
        assert!(s.set_options(true, 0, false));
        s
    }

    fn sticky() -> KeyState {
        let mut s = KeyState::new();
        assert!(s.set_options(false, SEMI, false));
        s
    }

    #[test]
    fn disabled_state_passes_presses_through_and_ignores_releases() {
        let mut s = KeyState::new();
        assert!(s.is_inactive());
        assert_eq!(s.press(0x20, 0), process(0x20));
        assert_eq!(s.press(SEMI, 0), process(SEMI));
        assert_eq!(s.press(b'k' as u32, 0), process(b'k' as u32));
        assert_eq!(s.release(0x20), ReleaseAction::Ignore);
        assert_eq!(s.trigger(), None);
    }

    #[test]
    fn shift_bit_is_removed_from_the_modifiers() {
        let mut s = KeyState::new();
        assert_eq!(
            s.press(b'K' as u32, MOD_SHIFT | MOD_CTRL),
            PressAction::Process {
                sticky: None,
                keysym: b'K' as u32,
                modifiers: MOD_CTRL,
            }
        );
    }

    #[test]
    fn sands_uppercases_a_letter_while_space_is_held() {
        let mut s = sands();
        assert_eq!(s.press(0x20, 0), PressAction::Consume);
        assert_eq!(s.press(b'k' as u32, 0), process(b'K' as u32));
        assert_eq!(s.release(0x20), ReleaseAction::Consume);
        assert_eq!(s.press(b'a' as u32, 0), process(b'a' as u32));
    }

    #[test]
    fn sands_tap_and_auto_repeat_give_one_space() {
        let mut s = sands();
        assert_eq!(s.press(0x20, 0), PressAction::Consume);
        for _ in 0..5 {
            assert_eq!(s.press(0x20, 0), PressAction::Consume);
        }
        assert_eq!(
            s.release(0x20),
            ReleaseAction::SpaceTap {
                sticky: None,
                trigger: false
            }
        );
        assert_eq!(s.release(0x20), ReleaseAction::Ignore);
    }

    #[test]
    fn sands_non_letter_is_unshifted_and_uses_the_space() {
        // E1
        let mut s = sands();
        s.press(0x20, 0);
        assert_eq!(s.press(b'1' as u32, 0), process(b'1' as u32));
        assert_eq!(s.press(0xFF0D, 0), process(0xFF0D));
        assert_eq!(s.release(0x20), ReleaseAction::Consume);
    }

    #[test]
    fn sands_ctrl_letter_is_not_shifted() {
        let mut s = sands();
        s.press(0x20, 0);
        assert_eq!(
            s.press(b'j' as u32, MOD_CTRL),
            PressAction::Process {
                sticky: None,
                keysym: b'j' as u32,
                modifiers: MOD_CTRL,
            }
        );
        assert_eq!(s.release(0x20), ReleaseAction::Consume);
    }

    #[test]
    fn sands_overlapping_presses_decide_at_press_time() {
        // E2
        let mut s = sands();
        assert_eq!(s.press(b'a' as u32, 0), process(b'a' as u32));
        assert_eq!(s.release(b'a' as u32), ReleaseAction::Ignore);
        s.press(0x20, 0);
        assert_eq!(s.press(b'b' as u32, 0), process(b'B' as u32));
        assert_eq!(s.release(0x20), ReleaseAction::Consume);
        assert_eq!(s.release(b'b' as u32), ReleaseAction::Ignore);
    }

    #[test]
    fn sands_tap_is_a_trigger_when_space_is_a_trigger_key() {
        // E4
        let mut s = KeyState::new();
        s.set_options(true, 0, true);
        s.press(0x20, 0);
        assert_eq!(
            s.release(0x20),
            ReleaseAction::SpaceTap {
                sticky: None,
                trigger: true
            }
        );
    }

    #[test]
    fn clear_drops_the_held_space() {
        // E5
        let mut s = sands();
        s.press(0x20, 0);
        s.clear();
        assert_eq!(s.release(0x20), ReleaseAction::Ignore);
    }

    #[test]
    fn release_without_a_seen_press_is_ignored() {
        // E6
        let mut s = sands();
        assert_eq!(s.release(0x20), ReleaseAction::Ignore);
    }

    #[test]
    fn modified_space_is_not_sands() {
        // E7
        for m in [MOD_SHIFT, MOD_CTRL, MOD_ALT, MOD_SUPER] {
            let mut s = sands();
            assert_eq!(
                s.press(0x20, m),
                PressAction::Process {
                    sticky: None,
                    keysym: 0x20,
                    modifiers: m & !MOD_SHIFT,
                }
            );
            assert_eq!(s.release(0x20), ReleaseAction::Ignore);
        }
    }

    #[test]
    fn trigger_uses_a_held_space() {
        let mut s = sands();
        s.press(0x20, 0);
        assert_eq!(s.trigger(), None);
        assert_eq!(s.release(0x20), ReleaseAction::Consume);
    }

    #[test]
    fn sticky_uppercases_the_next_letter() {
        let mut s = sticky();
        assert_eq!(s.press(SEMI, 0), PressAction::Consume);
        assert_eq!(s.pending_sticky_char(), Some(';'));
        assert_eq!(s.press(b'k' as u32, 0), process(b'K' as u32));
        assert_eq!(s.pending_sticky_char(), None);
        assert_eq!(s.press(b'a' as u32, 0), process(b'a' as u32));
    }

    #[test]
    fn sticky_twice_gives_the_key_once() {
        let mut s = sticky();
        assert_eq!(s.press(SEMI, 0), PressAction::Consume);
        assert_eq!(s.press(SEMI, 0), process(SEMI));
        assert_eq!(s.pending_sticky_char(), None);
    }

    #[test]
    fn sticky_then_other_key_types_the_key_first() {
        // E8, E10
        for key in [b'1' as u32, b'(' as u32, 0xFF0D, 0xFF1B, 0x20] {
            let mut s = sticky();
            s.press(SEMI, 0);
            assert_eq!(
                s.press(key, 0),
                PressAction::Process {
                    sticky: Some(SEMI),
                    keysym: key,
                    modifiers: 0,
                }
            );
        }
        let mut s = sticky();
        s.press(SEMI, 0);
        assert_eq!(
            s.press(b'J' as u32, MOD_CTRL),
            PressAction::Process {
                sticky: Some(SEMI),
                keysym: b'J' as u32,
                modifiers: MOD_CTRL,
            }
        );
    }

    #[test]
    fn sticky_backspace_cancels() {
        // E9
        let mut s = sticky();
        s.press(SEMI, 0);
        assert_eq!(s.press(0xFF08, 0), PressAction::Consume);
        assert_eq!(s.pending_sticky_char(), None);
    }

    #[test]
    fn sticky_trigger_returns_the_pending_key() {
        let mut s = sticky();
        s.press(SEMI, 0);
        assert_eq!(s.trigger(), Some(SEMI));
        assert_eq!(s.trigger(), None);
    }

    #[test]
    fn clear_drops_the_pending_sticky_key() {
        // E12
        let mut s = sticky();
        s.press(SEMI, 0);
        s.clear();
        assert_eq!(s.pending_sticky_char(), None);
        assert_eq!(s.press(b'k' as u32, 0), process(b'k' as u32));
    }

    #[test]
    fn invalid_sticky_keys_are_rejected() {
        // E13
        for k in [
            b'a' as u32,
            b'A' as u32,
            b'1' as u32,
            0x20,
            0x7F,
            0xFF0D,
            0x3B + 0x100,
        ] {
            let mut s = KeyState::new();
            assert!(!s.set_options(true, k, true));
            assert_eq!(s.options().sticky_keysym, 0);
            assert!(s.options().sands_enabled);
            assert!(s.options().space_is_trigger);
        }
        for k in [b';' as u32, b'!' as u32, b'~' as u32, b'/' as u32] {
            assert!(is_valid_sticky_keysym(k));
        }
    }

    #[test]
    fn sticky_and_sands_shift_once() {
        // E14
        let mut s = KeyState::new();
        s.set_options(true, SEMI, false);
        assert_eq!(s.press(SEMI, 0), PressAction::Consume);
        assert_eq!(s.press(0x20, 0), PressAction::Consume);
        assert_eq!(s.press(b'k' as u32, 0), process(b'K' as u32));
        assert_eq!(s.pending_sticky_char(), None);
        assert_eq!(s.release(0x20), ReleaseAction::Consume);
    }

    #[test]
    fn sticky_then_space_tap_types_the_key_first() {
        let mut s = KeyState::new();
        s.set_options(true, SEMI, false);
        s.press(SEMI, 0);
        s.press(0x20, 0);
        assert_eq!(
            s.release(0x20),
            ReleaseAction::SpaceTap {
                sticky: Some(SEMI),
                trigger: false
            }
        );
    }

    #[test]
    fn set_options_drops_the_state() {
        // E15
        let mut s = KeyState::new();
        s.set_options(true, SEMI, false);
        s.press(SEMI, 0);
        s.press(0x20, 0);
        s.set_options(true, SEMI, false);
        assert_eq!(s.pending_sticky_char(), None);
        assert_eq!(s.release(0x20), ReleaseAction::Ignore);
    }

    #[test]
    fn set_sands_changes_only_sands_and_drops_the_state() {
        let mut s = KeyState::new();
        s.set_options(false, SEMI, true);
        s.press(SEMI, 0);
        s.set_sands(true);
        assert_eq!(
            s.options(),
            KeyOptions {
                sands_enabled: true,
                sticky_keysym: SEMI,
                space_is_trigger: true
            }
        );
        assert_eq!(s.pending_sticky_char(), None);
        s.press(0x20, 0);
        s.set_sands(true);
        assert_eq!(s.release(0x20), ReleaseAction::Ignore);
    }

    #[test]
    fn set_sticky_keysym_changes_only_the_sticky_key() {
        let mut s = KeyState::new();
        s.set_options(true, 0, true);
        assert!(s.set_sticky_keysym(SEMI));
        assert_eq!(
            s.options(),
            KeyOptions {
                sands_enabled: true,
                sticky_keysym: SEMI,
                space_is_trigger: true
            }
        );
        s.press(SEMI, 0);
        assert!(!s.set_sticky_keysym(b'a' as u32));
        assert_eq!(s.options().sticky_keysym, 0);
        assert_eq!(s.pending_sticky_char(), None);
        assert!(s.options().sands_enabled && s.options().space_is_trigger);
        assert!(s.set_sticky_keysym(0));
    }
}

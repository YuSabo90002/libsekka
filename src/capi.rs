// SPDX-FileCopyrightText: 2026 yuta <yusabo90002@gmail.com>
//
// SPDX-License-Identifier: GPL-3.0-or-later

//! C ABI bindings
//!
//! Exposes libsekka's functionality as a C ABI. `unsafe` blocks are confined to
//! this module.
//!
//! Every FFI function catches panics with `catch_unwind` so that no panic
//! propagates across the FFI boundary. A NULL pointer is handled safely as a
//! no-op.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::panic::catch_unwind;
use std::ptr;
use std::slice;
use std::sync::Arc;
use std::time::Instant;

use crate::candidate::CandidateKind;
use crate::context::{ConversionState, RegistrationCursorMove, SekkaContext};
use crate::dictionary::immutable_dict::ImmutableFileDict;
use crate::dictionary::user_dict::UserDict;
use crate::dictionary::{DictError, Dictionary};
use crate::key_map::{
    is_lone_modifier_key, key_from_string, keysym_from_ibus_key, keysym_from_windows_key,
    normalize_key,
};
use crate::key_options::{
    is_valid_hint_keysym, is_valid_selection_keys, is_valid_selection_keys_with_symbols, KeyState,
    PressAction, ReleaseAction, MOD_SHIFT,
};

/// Helper that recognizes a Ctrl + letter key
///
/// fcitx5 normalizes Ctrl + letter to the uppercase keysym, so both the lowercase
/// and uppercase keysyms must be accepted (D-09, RESEARCH Pitfall 4).
fn ctrl_letter(keysym: u32, lower: u8) -> bool {
    let upper = lower.to_ascii_uppercase();
    keysym == lower as u32 || keysym == upper as u32
}

/// Ctrl modifier bit (the same value as fcitx5's `KeyState::Ctrl`)
const MOD_CTRL: u32 = 0x4;
/// Alt modifier bit (the same value as fcitx5's `KeyState::Alt`)
const MOD_ALT: u32 = 0x8;
/// Super modifier bit (the same value as fcitx5's `KeyState::Super`)
const MOD_SUPER: u32 = 0x40;

/// Decides whether a key press is a lone modifier key (D-03)
///
/// Covers Shift_L to Hyper_R (0xFFE1-0xFFEE), ISO_Lock to ISO_Level5_Lock
/// (0xFE01-0xFE13, including ISO_Level3_Shift 0xFE03), Mode_switch (0xFF7E) and
/// Num_Lock (0xFF7F). These change no state, no buffer and no last commit, and
/// count as unconsumed.
fn is_modifier_keysym(keysym: u32) -> bool {
    (0xFFE1..=0xFFEE).contains(&keysym)
        || (0xFE01..=0xFE13).contains(&keysym)
        || keysym == 0xFF7E
        || keysym == 0xFF7F
}

/// The keysym of the prefix/suffix marker `>` (M005; X11 keysym `greater`, equal to
/// its ASCII code point like every printable ASCII keysym)
const AFFIX_MARKER_KEYSYM: u32 = 0x3E;

/// Decides whether a key is a character key to accumulate in the romaji buffer
/// (D-03/D-20/D-21)
///
/// Romaji characters (D-20/D-21) are ASCII `a`-`z`, `A`-`Z`, `0`-`9`, the long
/// vowel mark `-` (which becomes `ー` by the rules in romaji.rs), plus the symbols
/// `.` `,` `@` `:` `!` `[` `]` `?` `;` `'` - that is, upstream `sekka-skip-chars`
/// (`emacs/sekka.el:122`) minus `=`, `` ` `` and `+`. Upstream buffers those three
/// during input and only interprets them at conversion time, as a phrase-search
/// marker (`=`) or okurigana markers (`` ` ``/`+`). Sekka does not accept them as
/// romaji characters: buffering them would leave Ctrl-J's behavior undefined, and
/// would not rescue other printable symbols such as `(` either (rejected for
/// D-158). Since D-158 (Phase 9), printable keys outside `is_romaji_char`
/// (including whitespace) are instead appended to the commit string by
/// `dispatch_input`. Digits are accepted together with upstream's number
/// conversion branch (D-21, `InputShape::NumberOnly` / `NumberPrefixed`). Every
/// other symbol and whitespace is a non-character key, except that the symbol
/// rules buffer `(` `)` `{` `}` `*` `/` right after a lone `z`
/// (`is_symbol_rule_key`).
fn is_romaji_char(keysym: u32) -> bool {
    matches!(
        keysym,
        0x30..=0x39 // 0-9
            | 0x41..=0x5A
            | 0x61..=0x7A
            | 0x2E // .
            | 0x2C // ,
            | 0x40 // @
            | 0x3A // :
            | 0x21 // !
            | 0x5B // [
            | 0x5D // ]
            | 0x3F // ?
            | 0x3B // ;
            | 0x27 // '
    ) || keysym == b'-' as u32
}

/// Decides whether a key is one of the symbols that the symbol rules (romaji.rs
/// `SYMBOL_RULES`) need in the buffer after a `z`: `(` `)` `{` `}` `*` `/`
///
/// None of them is a romaji character. They are buffered only when the romaji
/// typed so far is exactly `z`, a held `/` aside
/// (`SekkaContext::starts_symbol_rule`); anywhere
/// else they keep D-158 and, for `/`, the slash separator of D-220.
fn is_symbol_rule_key(keysym: u32) -> bool {
    matches!(keysym, 0x28 | 0x29 | 0x7B | 0x7D | 0x2A | 0x2F)
}

/// Decides whether a keysym is a printable ASCII character (D-158)
///
/// For printable ASCII, the X11 keysym matches the code point (the same
/// assumption `is_romaji_char` makes for `keysym as u8 as char`). This range
/// (0x20..=0x7E) includes space and every symbol not in `is_romaji_char`
/// (`+`, `` ` ``, `=` and so on). BackSpace (0xFF08), Enter (0xFF0D), Tab
/// (0xFF09), Escape (0xFF1B) and the arrow keys (0xFF51..=0xFF54) are outside
/// this range, so they keep the commit-and-forward behavior of D-03 (D-162).
/// Non-ASCII printable keysyms (e.g. Latin-1 Supplement) are out of scope for
/// D-158 (RESEARCH Open Question 1).
///
/// D-185 (Phase 11): the same range decides which Alt-held keys are committed as
/// text with Alt removed, so Latin-1 and the like stay out of range there too
/// (D-187 keeps them on the D-03/D-162 path).
fn is_printable_ascii(keysym: u32) -> bool {
    (0x20..=0x7E).contains(&keysym)
}

/// Key dispatch during reselection (the Selecting state) (D-09)
///
/// Returns false without deciding anything when Alt or Super is set (treated as an
/// other key). Every explicit key in the table of D-09 is decided first and only
/// then does a non-match return false (RESEARCH Pitfall 5: the structure decides
/// the whole key table before falling through to "other key"). The "other key" handling for a false return (confirm, then feed
/// the same key to dispatch_input) is done by the caller
/// (`sekka_context_process_key_event`). Since D-161 (Phase 9), BackSpace has its
/// own entry in this table (closes the candidate window and reverts to the
/// original romaji, D-160) instead of falling through to "other key" like it used
/// to. Since D-167 (Phase 10), Ctrl-R also has its own entry: it enters word
/// registration from inside the candidate window, exactly like from the commit
/// display state (`dispatch_input`'s own Ctrl-R branch); a shape refused by
/// `begin_registration` (D-169) is still consumed here and changes nothing else.
///
/// M008: Space (next candidate) and `q` (cancel) are no longer in this table, so
/// they take the "other key" path like any other character: Space confirms the
/// selected candidate and is appended to it (D-158), and `q` confirms it and
/// starts new romaji input. The next candidate stays on Ctrl-J/Ctrl-N and cancel
/// on Esc/Ctrl-G. This differs from upstream Sekka on purpose.
///
/// M013 (ddskk's candidate window): Ctrl-J/Ctrl-N move to the head of the next
/// page and Ctrl-P to the head of the previous page (`next_page`/`prev_page`),
/// instead of one candidate at a time. Enter/KP_Enter/Ctrl-M commit the
/// selected candidate and set `forward_key`, the same output as Enter in the
/// commit display state (the application gets the newline), instead of only
/// moving it into the commit display state. An unmodified selection key (a
/// lowercase letter, digit or symbol of `SekkaContext::selection_keys`) commits the
/// candidate at its position on the shown page and is not forwarded; a key
/// with no candidate at its position is consumed and does nothing
/// (`select_by_label`). Uppercase letters and keys that are not selection keys
/// keep the "other key" path.
fn handle_selecting_key(
    ctx: &mut SekkaContext,
    forward_key: &mut bool,
    keysym: u32,
    modifiers: u32,
) -> bool {
    let ctrl = (modifiers & MOD_CTRL) != 0;
    let other = (modifiers & (MOD_ALT | MOD_SUPER)) != 0;
    if other {
        return false;
    }

    if !ctrl && keysym == 0xFF08 {
        // D-161: closes the candidate window and reverts to the original romaji
        // (minus its last character), matching D-160 in the commit display state.
        // Nothing is committed and nothing is forwarded. `last_commit` is always
        // Some while Selecting (`begin_reselect` never enters without one), so
        // this is always consumed.
        let consumed = ctx.backspace();
        debug_assert!(
            consumed,
            "BackSpace during reselection must always be consumed (last_commit is Some)"
        );
        return true;
    }

    if ctrl {
        if ctrl_letter(keysym, b'j') || ctrl_letter(keysym, b'n') {
            ctx.next_page();
            return true;
        }
        if ctrl_letter(keysym, b'p') {
            ctx.prev_page();
            return true;
        }
        if ctrl_letter(keysym, b'm') {
            ctx.finalize_staged();
            *forward_key = true;
            return true;
        }
        if ctrl_letter(keysym, b'g') {
            ctx.cancel();
            return true;
        }
        if ctrl_letter(keysym, b'a') {
            ctx.select_kanji();
            return true;
        }
        if ctrl_letter(keysym, b'u') {
            ctx.select_hiragana();
            return true;
        }
        if ctrl_letter(keysym, b'i') || ctrl_letter(keysym, b'k') {
            ctx.select_katakana();
            return true;
        }
        if ctrl_letter(keysym, b'l') {
            ctx.select_hankaku();
            return true;
        }
        if ctrl_letter(keysym, b'e') {
            ctx.select_zenkaku();
            return true;
        }
        if ctrl_letter(keysym, b'r') {
            // D-167: Ctrl-R also enters registration from the reselection
            // window; a refused shape (D-169) is consumed and changes nothing.
            ctx.begin_registration();
            return true;
        }
        if ctrl_letter(keysym, b'x') {
            // #9: the next selection key names the candidate to delete.
            ctx.begin_purge();
            return true;
        }
        return false;
    }

    if keysym == 0xFF0D || keysym == 0xFF8D {
        // M013: commit the selected candidate and forward the key, like Enter
        // in the commit display state.
        ctx.finalize_staged();
        *forward_key = true;
        return true;
    }
    if keysym == 0xFF1B {
        ctx.cancel();
        return true;
    }

    // M013: a selection key picks a candidate on the shown page. The keysym of
    // a lowercase letter, a digit or a printable ASCII symbol is its ASCII
    // code point.
    if is_selection_keysym(ctx.selection_keys(), keysym) {
        let consumed = ctx.select_by_label(keysym as u8 as char);
        debug_assert!(
            consumed,
            "a selection key is always consumed while Selecting"
        );
        return true;
    }

    false
}

/// Whether `keysym` is one of the selection keys `keys` (M013)
///
/// Selection keys are printable ASCII (letters, digits and, through
/// `sekka_context_set_selection_keys_v2`, symbols), whose keysyms are their
/// ASCII code points; no keysym from 0x80 up is a selection key.
fn is_selection_keysym(keys: &[char], keysym: u32) -> bool {
    keysym < 0x80 && keys.contains(&(keysym as u8 as char))
}

/// Mirrors the key table `handle_selecting_key` consumes (D-177)
///
/// A copy of the D-09 table above (including D-161's BackSpace and D-167's
/// Ctrl-R) as a pure predicate with no `SekkaContext` side effects, so
/// `would_forward_outside_registration` can ask "is this one of the keys the
/// candidate window itself handles" without calling into the context. Kept
/// in step with `handle_selecting_key` by the exhaustive agreement test
/// `selecting_table_predicate_agrees_with_handle_selecting_key`. `selection_keys`
/// are the active step's selection keys (M013), which the table also consumes
/// without modifiers.
fn is_selecting_table_key(selection_keys: &[char], keysym: u32, modifiers: u32) -> bool {
    let ctrl = (modifiers & MOD_CTRL) != 0;
    let other = (modifiers & (MOD_ALT | MOD_SUPER)) != 0;
    if other {
        return false;
    }
    if ctrl {
        return ctrl_letter(keysym, b'j')
            || ctrl_letter(keysym, b'n')
            || ctrl_letter(keysym, b'p')
            || ctrl_letter(keysym, b'm')
            || ctrl_letter(keysym, b'g')
            || ctrl_letter(keysym, b'a')
            || ctrl_letter(keysym, b'u')
            || ctrl_letter(keysym, b'i')
            || ctrl_letter(keysym, b'k')
            || ctrl_letter(keysym, b'l')
            || ctrl_letter(keysym, b'e')
            || ctrl_letter(keysym, b'r')
            || ctrl_letter(keysym, b'x');
    }
    matches!(keysym, 0xFF08 | 0xFF0D | 0xFF8D | 0xFF1B)
        || is_selection_keysym(selection_keys, keysym)
}

/// The candidate kinds a kind key picks outside the candidate window: Ctrl-U
/// hiragana, Ctrl-I/Ctrl-K katakana, Ctrl-L half-width and Ctrl-E full-width
/// alphabet (the same keys as `handle_selecting_key`'s, D-09). `None` for any
/// other keysym. The caller checks that Ctrl is held.
fn kind_key_kinds(keysym: u32) -> Option<&'static [CandidateKind]> {
    if ctrl_letter(keysym, b'u') {
        Some(&[CandidateKind::Hiragana])
    } else if ctrl_letter(keysym, b'i') || ctrl_letter(keysym, b'k') {
        Some(&[CandidateKind::Katakana])
    } else if ctrl_letter(keysym, b'l') {
        Some(&[CandidateKind::AlphabetHankaku])
    } else if ctrl_letter(keysym, b'e') {
        Some(&[CandidateKind::AlphabetZenkaku])
    } else {
        None
    }
}

/// Key dispatch during input (the Input state) (D-03/D-12/D-13; D-160 replaces
/// D-13's BackSpace rule, Phase 9)
///
/// The trigger (start conversion / start reselection / next candidate) is split
/// out into `sekka_context_trigger()` (D-110) and this function no longer handles
/// it. Ctrl-J used to be hardcoded here and delegated to
/// `process_key('\0', true)`, but since D-108 (the C++ side decides the trigger
/// key with `Key::checkKeyList`, routes matching keys to
/// `sekka_context_trigger()` and everything else to this function), "is this the
/// trigger key" is decided solely by the C++-side configuration
/// (`SekkaConfig::triggerKey`). By the time a key reaches this function it is
/// certain not to be the trigger (even the default Ctrl-J never arrives here,
/// because a match on the C++ side routes it to `sekka_context_trigger()`).
/// Therefore **even a literal Ctrl-J** gets no special treatment and falls into
/// the "anything else" branch below (commit the romaji as it is and forward,
/// D-03), like any other Ctrl + letter key. This is what makes conversion stop
/// happening on the old Ctrl-J right after the TriggerKey is changed (pinned by
/// the E2E tests of D-106/D-108/D-111).
///
/// Everything below is non-trigger key handling. D-13 used to say: BackSpace is
/// forwarded as it is when the D-12 flush produced output, and edits the preedit
/// otherwise. D-160 (Phase 9) replaces this: BackSpace is judged *before* the
/// D-12 flush (RESEARCH Pattern 2 — judging it after would commit the staged
/// candidate first) and, in the commit display state, reverts to the original
/// romaji instead of committing (see `SekkaContext::backspace`). For every other
/// key, `flush_last_commit` commits any unsent staged candidate exactly once
/// (D-12: the single rule that "every key other than the trigger and BackSpace
/// commits and forwards that key to the application"); romaji character keys
/// accumulate in the buffer; any other non-character key either commits the
/// romaji as it is or forwards the flush result. Since D-158 (Phase 9), a
/// printable ASCII key without Ctrl/Alt/Super that is not a romaji character
/// (space and every symbol not accepted by `is_romaji_char`) is instead appended
/// to whatever this key event commits and is not forwarded (D-162 keeps the
/// Ctrl/Alt/Super and non-printable case as-is).
///
/// D-167 (Phase 10): Ctrl-R in the commit display state (a staged candidate is
/// present) enters word registration instead. It is judged first, before even
/// the BackSpace check, and in particular before the single D-12 flush point
/// below - flushing first would commit `last_commit` and lose the typed
/// reading it carries (the same reason BackSpace is judged early, D-160). A
/// shape refused by `begin_registration` (D-169, a later plan) is still
/// consumed here and changes nothing else. Outside the commit display state
/// (nothing staged, or still typing romaji) Ctrl-R falls through unchanged and
/// keeps D-03's plain Ctrl+letter handling.
///
/// M008: the kind keys (`kind_key_kinds`: Ctrl-U hiragana, Ctrl-I/Ctrl-K katakana,
/// Ctrl-L half-width and Ctrl-E full-width alphabet) in the commit display state
/// switch the staged candidate to the first candidate of that kind without opening
/// the candidate window (`SekkaContext::restage_first_of`). On the romaji being
/// typed they convert it straight to that kind, leaving the same commit display
/// state as Ctrl-J and then the key (`SekkaContext::convert_buffer_to`). Like
/// Ctrl-R they are judged before the D-12 flush, so nothing is committed, learned
/// or forwarded; with no candidate of that kind the key is still consumed and
/// changes nothing (the romaji stays as typed). The next key commits the word
/// through the usual flush. The other Ctrl + letter keys (Ctrl-A and the rest)
/// keep the D-12 commit-and-forward handling, and with nothing staged and no
/// romaji the kind keys keep D-03's.
///
/// D-185 (Phase 11): a printable ASCII key held with Alt (but neither Ctrl nor
/// Super) is committed as that character with Alt removed, appended to whatever
/// this key event commits (the romaji buffer, or the word the D-12 flush above
/// produced) or alone when there is nothing, in a single CommitString. Unlike
/// D-158 it is consumed even when empty, and it is never forwarded (D-155). D-186:
/// Shift is already reflected in the keysym, so Alt+Shift+d arrives as `D`.
/// D-187/D-188: an Alt key that is not a printable character, and any key with
/// Ctrl or Super (with or without Alt), stay on the D-03/D-162 commit-and-forward
/// path.
///
/// D-220 (Phase 15): `/` without Ctrl/Alt/Super, with something in the romaji
/// buffer, commits the buffer as it is and holds the `/` at the head of the buffer;
/// Ctrl-J later drops that one `/` and converts only what follows it. With an empty
/// buffer `/` stays on the D-158 path, and with Alt (D-185) or Ctrl/Super
/// (D-03/D-162) it keeps its existing handling.
///
/// M005: when `affix_marker` is true, `>` without Ctrl/Alt/Super is buffered as part
/// of the romaji (the SKK prefix/suffix marker), wherever it is typed: with an empty
/// buffer (it is not handed to the application), after romaji, or while a converted
/// word is staged (the D-12 flush above commits and learns that word first). Ctrl-J
/// interprets it (`SekkaContext::build_affix_candidates`); any other key commits the
/// buffer with the `>` as typed, exactly what D-158 used to commit. Judged after the
/// D-12 flush and the `/` branch, so the slash separator and the other symbols keep
/// their paths. The full-width `＞` never arrives here as `0x3E` and is not a marker.
/// `affix_marker` is false only for the inner step of word registration
/// (`handle_registration_key`), where `>` keeps its D-158/D-177 handling.
///
/// Symbol rules: `(` `)` `{` `}` `*` `/` without Ctrl/Alt/Super are buffered when
/// the romaji typed so far is exactly `z` (after a held `/` too) and the key is neither the hint key in
/// effect nor the sticky shift key, so that `z(` and the like can be converted
/// with Ctrl-J. Judged after the D-12 flush and before the D-220 slash
/// separator; in every other case these keys keep D-158 and D-220.
fn dispatch_input(
    ctx: &mut SekkaContext,
    forward_key: &mut bool,
    keysym: u32,
    modifiers: u32,
    affix_marker: bool,
) -> c_int {
    let ctrl = (modifiers & MOD_CTRL) != 0;
    let other = (modifiers & (MOD_ALT | MOD_SUPER)) != 0;
    let alt_only = (modifiers & MOD_ALT) != 0 && !ctrl && (modifiers & MOD_SUPER) == 0;

    if ctrl && !other && ctrl_letter(keysym, b'r') && ctx.has_staged_candidate() {
        ctx.begin_registration();
        return 1;
    }

    // #9: Ctrl-X on the staged first candidate asks about deleting it
    // (judged before the D-12 flush, like Ctrl-R above). With nothing staged
    // the key keeps its usual handling below.
    if ctrl && !other && ctrl_letter(keysym, b'x') && ctx.begin_purge() {
        return 1;
    }

    // M008: switch the staged candidate in place (judged before the D-12 flush,
    // like Ctrl-R above). On the romaji being typed, the same keys convert it
    // straight to that kind, as Ctrl-J and then the key would. Both return false
    // when neither applies, and then the key falls through to D-03 unchanged.
    if ctrl && !other {
        if let Some(kinds) = kind_key_kinds(keysym) {
            if ctx.restage_first_of(kinds) || ctx.convert_buffer_to(kinds) {
                return 1;
            }
        }
    }

    // D-160: BackSpace is judged before the single D-12 flush point below
    // (placing it after would commit the staged candidate first — RESEARCH
    // Pattern 2). SekkaContext::backspace reverts a staged candidate to its
    // original romaji instead of committing it; it commits nothing and forwards
    // nothing. Once the romaji buffer is exhausted, a further BackSpace is
    // unconsumed and reaches the application untouched, as an ordinary BackSpace.
    if !ctrl && !other && keysym == 0xFF08 {
        return if ctx.backspace() { 1 } else { 0 };
    }

    // M021: the hint key on the staged first candidate, with a body that can
    // take a hint, puts the romaji of that Ctrl-J back with the key appended
    // instead of committing the candidate (judged before the D-12 flush, like
    // BackSpace). Anywhere else the key keeps its existing handling below.
    if !ctrl
        && !other
        && is_printable_ascii(keysym)
        && ctx.begin_hint_after_conversion(keysym as u8 as char)
    {
        return 1;
    }

    // M021: Esc and Ctrl-G while such a hint is typed put back the staged
    // candidate shown before the hint key; nothing is committed or forwarded.
    let cancel_key = (!ctrl && keysym == 0xFF1B) || (ctrl && ctrl_letter(keysym, b'g'));
    if !other && cancel_key && ctx.cancel_hint() {
        return 1;
    }

    // The single flush point of D-12, for every key other than BackSpace: commit
    // any unsent staged candidate exactly once, here (following the Anti-Patterns
    // entry "flushing in several places" in RESEARCH.md, this happens once per
    // key event and only here).
    let flushed = ctx.flush_last_commit();

    // Symbol rules: right after a lone `z`, `(` `)` `{` `}` `*` `/` are buffered
    // like romaji characters (`z(` + Ctrl-J -> `（`); see `starts_symbol_rule`.
    if !ctrl && !other && is_symbol_rule_key(keysym) && ctx.starts_symbol_rule(keysym as u8 as char)
    {
        ctx.process_key(keysym as u8 as char, false);
        return 1;
    }

    // D-220 (Phase 15): `/` with something in the romaji buffer commits the buffer as
    // it is (the left side is not converted) and holds the `/` at the head of the
    // buffer; with an empty buffer it falls through to D-158 below as before
    // (SLASH-04). Placed after the single flush so that a true `flushed` (romaji
    // buffer empty) and a held `/` can never both happen.
    if !ctrl && !other && keysym == 0x2F && ctx.commit_and_hold_slash() {
        debug_assert!(!flushed);
        return 1;
    }

    // M005: the prefix/suffix marker `>` (keysym 0x3E; Shift is already applied to
    // the keysym) is buffered like a romaji character. Placed after the single D-12
    // flush, so a staged word is committed and learned before the `>` is held.
    if affix_marker && !ctrl && !other && keysym == AFFIX_MARKER_KEYSYM {
        ctx.process_key('>', false);
        return 1;
    }

    if !ctrl && !other && is_romaji_char(keysym) {
        ctx.process_key(keysym as u8 as char, false);
        return 1;
    }

    // M012: a hint key that is not a romaji character (`+` and the like) is
    // buffered only after a body that can take a hint, or after an earlier hint
    // key; anywhere else it takes the D-158 path below as before. A hint key that
    // is a romaji character (`;`) was buffered above, as always.
    if !ctrl && !other && is_printable_ascii(keysym) && ctx.accepts_hint_key(keysym as u8 as char) {
        ctx.process_key(keysym as u8 as char, false);
        return 1;
    }

    // D-158: a printable ASCII key that is not `is_romaji_char` (space, `+`, `(`,
    // `=`, `` ` `` and so on) is appended to whatever this key event commits (the
    // romaji buffer, or the commit-display word the D-12 flush above already
    // produced) and goes out in a single CommitString; it is not forwarded. When
    // there is nothing to commit it stays unconsumed and reaches the application
    // untouched.
    if !ctrl && !other && is_printable_ascii(keysym) {
        return if ctx.commit_with_trailing_char(keysym as u8 as char) {
            1
        } else {
            0
        };
    }

    // D-185/D-186 (Phase 11): a printable ASCII key (the same 0x20..=0x7E range as
    // D-158) held with Alt but neither Ctrl nor Super is committed as text with Alt
    // removed, the only way to strip a modifier under fcitx5's Wayland frontend
    // (D-184: a forwarded key carries the physically held modifiers). Shift is
    // already applied to the keysym (D-186); fcitx5-sekka passes the unnormalized
    // keysym for these keys. It is committed even when there is nothing else to
    // commit, and the forward flag is left alone so the committed character and the
    // key are never both delivered (D-155). D-187/D-188 keep a non-printable key
    // with Alt, and any key with Ctrl or Super, on the D-03/D-162 path below.
    if alt_only && is_printable_ascii(keysym) {
        ctx.commit_alt_passthrough_char(keysym as u8 as char);
        return 1;
    }

    // Anything else (non-character keys, including keys with Ctrl/Alt/Super).
    // Since Phase 11 (D-185), what reaches here is only a non-character key (with
    // or without Alt, D-187) or a key with Ctrl or Super (whether or not Alt is
    // also held, D-188); an Alt-only printable key was committed above.
    // Earlier description: commit the romaji as it is and forward the key too (D-03). Since D-158
    // (Phase 9), the only keys that reach this branch are non-printable keys and
    // Ctrl/Super-modified keys, plus Alt-modified non-printable keys (D-166:
    // history kept, not erased; D-185 moved Alt-only printable keys above).
    if ctx.commit_raw_romaji() {
        *forward_key = true;
        return 1;
    }
    // The invariant (a true `flushed` means the romaji buffer is empty) makes it
    // impossible for commit_raw_romaji above and this branch to both apply.
    if flushed {
        *forward_key = true;
        return 1;
    }
    0
}

/// Dispatches a key event to the input context that should receive it
/// (D-171/ARCHITECTURE case C, Phase 10)
///
/// Selects between `handle_selecting_key` and `dispatch_input` by
/// `ctx.state()`, and on a `handle_selecting_key` miss, confirms and
/// reprocesses through `dispatch_input` exactly as
/// `sekka_context_process_key_event` used to do inline. This is the whole
/// non-trigger key-routing decision, factored out so `handle_registration_key`
/// can send a key to the innermost registration step's context the same way
/// the top-level FFI entry point sends it to the top-level context.
fn route_key(
    ctx: &mut SekkaContext,
    forward_key: &mut bool,
    keysym: u32,
    modifiers: u32,
    affix_marker: bool,
) -> c_int {
    if ctx.state() == ConversionState::Selecting {
        if handle_selecting_key(ctx, forward_key, keysym, modifiers) {
            return 1;
        }
        // M021: the hint key closes the window and puts the romaji of the
        // Ctrl-J back with the key appended, without confirming the selected
        // candidate (see `SekkaContext::begin_hint_after_conversion`).
        if (modifiers & (MOD_CTRL | MOD_ALT | MOD_SUPER)) == 0
            && is_printable_ascii(keysym)
            && ctx.begin_hint_after_conversion(keysym as u8 as char)
        {
            return 1;
        }
        // Other key (D-09): confirm with the selected candidate, then
        // reprocess the same key as the Input state (with an empty buffer). A
        // character key starts new romaji input; a printable key is appended
        // to the confirmed candidate (D-158); a non-printable key is
        // forwarded (D-03/D-162). An Alt-only printable key is never matched
        // against D-09's table, so it too lands here: the confirmed candidate gets
        // the character appended without Alt (D-185).
        ctx.confirm();
        let result = dispatch_input(ctx, forward_key, keysym, modifiers, affix_marker);
        if result == 0 {
            *forward_key = true;
            return 1;
        }
        return result;
    }

    dispatch_input(ctx, forward_key, keysym, modifiers, affix_marker)
}

/// Whether, outside registration, this key would reach `dispatch_input`'s
/// "Anything else" branch and be committed and forwarded to the application
/// in the active step's current state (D-177)
///
/// Covers Tab, the arrow keys, Home, End, Delete, the F keys, Ctrl + a
/// letter not in the D-09 table, Ctrl-R with nothing staged, the kind keys
/// (Ctrl-U/Ctrl-I/Ctrl-K/Ctrl-L/Ctrl-E) with nothing staged and no romaji typed,
/// and every
/// Alt/Super-modified key - the keys that, outside registration, `dispatch_input`
/// or `handle_selecting_key`'s own miss-and-fall-through would ultimately
/// commit and forward (the unmodified arrow keys, Home, End and Delete never
/// get here while registering: `handle_registration_key` handles them as
/// cursor keys first). `false` for every key `handle_registration_key`
/// should still route to the inner step: BackSpace and printable ASCII
/// (handled by their own dedicated branches below, D-158/D-175), the D-09
/// table while `active` is in the Selecting state (so the candidate window
/// keeps working, D-178), Ctrl-R while a candidate is staged (D-171's
/// recursive entry), and the kind keys while a candidate is staged or romaji is
/// typed (M008: they switch the innermost step's staged candidate, or convert its
/// romaji, to that kind, the same way as outside registration). Alt/Super always forward (D-177: "Alt＋キーも、登録中は
/// 何もしない"), checked first so it takes priority even inside the
/// candidate window.
///
/// Since Alt-only printable keys stopped being forwarded outside registration
/// (D-185, Phase 11: they now commit the character without Alt instead), the
/// answer for Alt/Super here reads as "do nothing while registering" more than
/// "would be forwarded outside registration". Registration still swallows them
/// here as before: D-185's table row for registration is D-177 unchanged.
fn would_forward_outside_registration(active: &SekkaContext, keysym: u32, modifiers: u32) -> bool {
    let ctrl = (modifiers & MOD_CTRL) != 0;
    let other = (modifiers & (MOD_ALT | MOD_SUPER)) != 0;
    if other {
        return true;
    }
    if active.state() == ConversionState::Selecting
        && is_selecting_table_key(active.selection_keys(), keysym, modifiers)
    {
        return false;
    }
    if ctrl {
        if kind_key_kinds(keysym).is_some() {
            return !(active.has_staged_candidate() || active.has_romaji());
        }
        return !(ctrl_letter(keysym, b'r') && active.has_staged_candidate());
    }
    !(keysym == 0xFF08 || is_printable_ascii(keysym))
}

/// The cursor key a keysym stands for inside the word being assembled during
/// registration: Left/Right/Home/End and their keypad twins (KP_Left,
/// KP_Right, KP_Home, KP_End) move the cursor, Delete/KP_Delete deletes the
/// character after it (`None`). Any other keysym is not a cursor key.
fn registration_cursor_key(keysym: u32) -> Option<Option<RegistrationCursorMove>> {
    match keysym {
        0xFF51 | 0xFF96 => Some(Some(RegistrationCursorMove::Left)),
        0xFF53 | 0xFF98 => Some(Some(RegistrationCursorMove::Right)),
        0xFF50 | 0xFF95 => Some(Some(RegistrationCursorMove::Home)),
        0xFF57 | 0xFF9C => Some(Some(RegistrationCursorMove::End)),
        0xFFFF | 0xFF9F => Some(None),
        _ => None,
    }
}

/// Dispatches a key event while registering (D-172/D-173/D-174/D-175/D-176/
/// D-177/D-178/REG-02, Phase 10)
///
/// The final form of the registration-mode key table (D-178), evaluated in
/// this order - each branch calls `ctx.absorb_registration_output()` before
/// returning, pulling any newly committed inner output up into `draft`
/// (REG-02) even on an early return, so the caller never has to remember to
/// call it separately:
/// 1. Enter/KP_Enter with no modifier finishes the current registration step
///    (`finish_registration`, D-172/D-176).
/// 2. An unmodified Esc or Ctrl-G cancels the step (D-174) - unless the
///    innermost step's own candidate window is open, in which case they only
///    close that window (routed through `route_key` so `handle_selecting_key`'s
///    own Esc/Ctrl-G entries handle it, D-09), leaving the registration
///    session itself in place; likewise, while a hint typed after Ctrl-J is
///    in progress there, they only put back that step's staged candidate
///    (M021). `q` is not a cancel key (M008): inside the
///    candidate window it confirms the selected candidate and starts new
///    romaji input, like any other character.
/// 3. BackSpace: routed to the inner step first via `route_key` exactly like
///    an ordinary key (closes the candidate window and/or reverts to the
///    original romaji, D-160/D-161, when there is something for it to act
///    on); when that leaves it unconsumed (the innermost step had nothing to
///    delete), the character before the cursor in the word being assembled
///    is deleted instead (`pop_registration_draft`, D-175) - and when the
///    cursor is at the start of the word (or the word is empty), this is
///    simply a no-op (the reading is never touched and nothing is
///    forwarded).
/// 4. Left/Right/Home/End/Delete with no Ctrl/Alt/Super (and their keypad
///    twins, the same way KP_Enter accompanies Enter) first commit whatever
///    the innermost step shows, through exactly the path the same key takes
///    outside registration (`route_key`: the candidate window confirms its
///    selected candidate, the D-12 flush commits and learns a staged
///    candidate, romaji being typed is committed as it is, D-03), and that
///    commit goes into the word at the cursor (the cursor moves past it).
///    Only then do they move the cursor inside the innermost step's word or
///    delete the character after it
///    (`move_registration_cursor`/`delete_registration_draft_forward`), just
///    as when the innermost step showed nothing. Never forwarded: the
///    forward request `route_key` makes for these keys is discarded
///    (REG-02).
/// 5. A key that `would_forward_outside_registration` says would reach the
///    application outside registration is consumed and changes nothing at
///    all (D-177) - not even routed to the inner step, so the candidate that
///    may be staged there (commit display or the candidate window) is left
///    exactly as it was.
/// 6. Everything else is routed to the inner step's context via `route_key`,
///    exactly like an ordinary key event. When that leaves it unconsumed and
///    the key is a printable ASCII character with no modifier, it is
///    inserted into the word at the cursor instead
///    (`push_registration_draft`, D-177/D-158) -
///    even when the innermost step's own buffer is empty, matching what
///    `commit_with_trailing_char` does outside registration.
///
/// In branches 3 and 6, `route_key`'s own forward-key output parameter is
/// always discarded: nothing typed while registering is ever forwarded to the
/// application (REG-02). Branch 5 already stops every key that would have set
/// it before `route_key` is ever called, except Ctrl-M in the innermost step's
/// candidate window (M013), which commits the selected candidate into the word
/// at the cursor; branches 3 and 6 assert it stayed `false` otherwise. Branch 4 discards it
/// too, without that assertion: a cursor key is one `route_key` would
/// forward after committing, which is exactly the commit branch 4 wants.
fn handle_registration_key(ctx: &mut SekkaContext, keysym: u32, modifiers: u32) {
    let ctrl = (modifiers & MOD_CTRL) != 0;
    let other = (modifiers & (MOD_ALT | MOD_SUPER)) != 0;

    // #9: deleting a dictionary entry is not offered while registering; Ctrl-X
    // is consumed and changes nothing, even in a step's candidate window.
    if ctrl && !other && ctrl_letter(keysym, b'x') {
        return;
    }

    // 1. Enter / KP_Enter (D-172/D-176).
    if !ctrl && !other && (keysym == 0xFF0D || keysym == 0xFF8D) {
        ctx.finish_registration();
        ctx.absorb_registration_output();
        return;
    }

    // 2. Esc / Ctrl-G (D-174/D-179).
    let esc = !ctrl && keysym == 0xFF1B;
    let ctrl_g = ctrl && ctrl_letter(keysym, b'g');
    if !other && (esc || ctrl_g) {
        // M021: a hint typed after Ctrl-J in the innermost step goes back to
        // that step's staged candidate, as outside registration.
        if ctx.active().state() == ConversionState::Selecting
            || ctx.active().is_typing_hint_after_conversion()
        {
            let mut discarded_forward = false;
            route_key(
                ctx.active_mut(),
                &mut discarded_forward,
                keysym,
                modifiers,
                false,
            );
        } else {
            ctx.cancel_registration();
        }
        ctx.absorb_registration_output();
        return;
    }

    // 3. BackSpace (D-175).
    if !ctrl && !other && keysym == 0xFF08 {
        let mut discarded_forward = false;
        let consumed = route_key(
            ctx.active_mut(),
            &mut discarded_forward,
            keysym,
            modifiers,
            false,
        );
        debug_assert!(!discarded_forward);
        if consumed == 0 {
            ctx.pop_registration_draft();
        }
        ctx.absorb_registration_output();
        return;
    }

    // 4. Cursor keys inside the word being assembled: commit what the
    // innermost step shows at the cursor first (the same path as outside
    // registration, forward request discarded), then move or delete.
    if !ctrl && !other {
        if let Some(action) = registration_cursor_key(keysym) {
            let mut discarded_forward = false;
            route_key(
                ctx.active_mut(),
                &mut discarded_forward,
                keysym,
                modifiers,
                false,
            );
            ctx.absorb_registration_output();
            match action {
                Some(motion) => {
                    ctx.move_registration_cursor(motion);
                }
                None => {
                    ctx.delete_registration_draft_forward();
                }
            }
            ctx.absorb_registration_output();
            return;
        }
    }

    // 5. Keys that would reach the application outside registration (D-177):
    // consumed without touching the inner step at all.
    if would_forward_outside_registration(ctx.active(), keysym, modifiers) {
        ctx.absorb_registration_output();
        return;
    }

    // 6. Everything else -> the inner step; a printable-ASCII miss is
    // inserted into the word at the cursor instead (D-177/D-158).
    let ctrl_m_selecting =
        ctrl && ctrl_letter(keysym, b'm') && ctx.active().state() == ConversionState::Selecting;
    let mut discarded_forward = false;
    let consumed = route_key(
        ctx.active_mut(),
        &mut discarded_forward,
        keysym,
        modifiers,
        false,
    );
    debug_assert!(!discarded_forward || ctrl_m_selecting);
    if consumed == 0 && !ctrl && !other && is_printable_ascii(keysym) {
        ctx.push_registration_draft(keysym as u8 as char);
    }
    ctx.absorb_registration_output();
}

// ---------------------------------------------------------------------------
// Opaque pointer types
// ---------------------------------------------------------------------------

/// Input context for the FFI (an opaque pointer)
///
/// The C side only ever handles it as a pointer.
/// It holds a `SekkaContext` internally.
pub struct SekkaContextFfi {
    ctx: SekkaContext,
    /// Whether the raw key of the previous key event should be forwarded to the
    /// application (D-03). Taking it with `sekka_context_take_forward_key` resets
    /// it to false.
    forward_key: bool,
    /// SandS and sticky shift (M010), applied before the existing key handling
    keys: KeyState,
    /// The hint key accepted by `sekka_context_set_hint_key` (M012), or 0 when
    /// hints are off. It is in effect only while it differs from the sticky
    /// shift key (`apply_hint_key`).
    hint_keysym: u32,
    /// The conversion trigger keys of `sekka_context_handle_key`, each already
    /// normalized (`key_map::normalize_key`). Ctrl+j alone for a new context.
    trigger_keys: Vec<(u32, u32)>,
    /// Whether a forward that a key release asks for is turned into a commit of
    /// the key's character (`sekka_context_set_release_forward_as_text`). Off
    /// for a new context.
    release_forward_as_text: bool,
}

impl SekkaContextFfi {
    /// Hands the hint key in effect (M012) and the sticky shift key (for the
    /// symbol rules) to the context
    ///
    /// Called by both `sekka_context_set_hint_key` and
    /// `sekka_context_set_key_options`, so the result does not depend on which
    /// is called last: a hint key equal to the sticky shift key is not in
    /// effect, and sticky shift keeps the key.
    fn apply_hint_key(&mut self) {
        let key = self.hint_keysym;
        let sticky = self.keys.options().sticky_keysym;
        let in_effect = key != 0 && key != sticky;
        self.ctx
            .set_hint_key(in_effect.then_some(key as u8 as char));
        // The symbol rules leave the sticky shift key alone, so the context is
        // told which key it is.
        self.ctx
            .set_sticky_key((sticky != 0).then_some(sticky as u8 as char));
    }
}

/// Dictionary handle for the FFI (an opaque pointer)
///
/// The C side only ever handles it as a pointer.
/// It holds an `Arc<dyn Dictionary>` internally and can be shared by several contexts.
pub struct SekkaDictionaryFfi {
    dict: Arc<dyn Dictionary>,
}

// ---------------------------------------------------------------------------
// Version string
// ---------------------------------------------------------------------------

/// The library version string (NUL-terminated)
static VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "\0");

// ---------------------------------------------------------------------------
// T026a: context management
// ---------------------------------------------------------------------------

/// Creates a new input context
///
/// The caller is responsible for freeing it with `sekka_context_free` after use.
/// Returns NULL when creation fails (on panic).
#[no_mangle]
pub extern "C" fn sekka_context_new() -> *mut SekkaContextFfi {
    catch_unwind(|| {
        let ffi = Box::new(SekkaContextFfi {
            ctx: SekkaContext::new(),
            forward_key: false,
            keys: KeyState::new(),
            hint_keysym: 0,
            trigger_keys: vec![normalize_key(DEFAULT_TRIGGER_KEY.0, DEFAULT_TRIGGER_KEY.1)],
            release_forward_as_text: false,
        });
        Box::into_raw(ffi)
    })
    .unwrap_or(ptr::null_mut())
}

/// Frees an input context
///
/// Passing a NULL pointer does nothing.
/// It must not be called more than once for the same pointer (undefined behaviour).
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
/// After the call, `ctx` is invalid.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_free(ctx: *mut SekkaContextFfi) {
    if ctx.is_null() {
        return;
    }
    let _ = catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        drop(Box::from_raw(ctx));
    }));
}

/// Resets the state of an input context
///
/// Clears the preedit, the output queue and the romaji buffer, and drops a held
/// SandS Space and a pending sticky shift key (M010). The dictionary list and the
/// key options are not reset.
/// Passing a NULL pointer does nothing.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_reset(ctx: *mut SekkaContextFfi) {
    if ctx.is_null() {
        return;
    }
    let _ = catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        ctx.keys.clear();
        ctx.ctx.reset();
    }));
}

/// Sets the SandS and sticky shift options (M010)
///
/// # Arguments
/// * `ctx` - pointer to the input context
/// * `sands_enabled` - non-zero enables SandS (a held unmodified Space shifts the
///   letters `a`-`z`; a Space pressed and released alone is a Space)
/// * `sticky_keysym` - 0 disables sticky shift; otherwise the keysym of the
///   sticky shift key, which must be printable ASCII from 0x21 to 0x7E other
///   than a digit or a letter
/// * `space_is_trigger` - non-zero when an unmodified Space is one of the
///   conversion trigger keys, so a Space pressed and released alone converts
///
/// Every call drops a held Space and a pending sticky key. A new context starts
/// as if called with (0, 0, 0).
///
/// # Returns
/// 1 when all three values were applied. 0 for a NULL pointer or on panic. 0 also
/// when `sticky_keysym` is not accepted: sticky shift is then disabled and the
/// other two values are still applied.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_set_key_options(
    ctx: *mut SekkaContextFfi,
    sands_enabled: c_int,
    sticky_keysym: u32,
    space_is_trigger: c_int,
) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        let applied =
            ctx.keys
                .set_options(sands_enabled != 0, sticky_keysym, space_is_trigger != 0);
        // M012: the hint key is in effect only while it differs from the sticky key.
        ctx.apply_hint_key();
        if applied {
            1
        } else {
            0
        }
    }))
    .unwrap_or(0)
}

/// Sets the hint key that narrows the candidates (M012, ddskk's skk-hint)
///
/// With a hint key, `Kandou;aida` + Ctrl-J converts `Kandou` and keeps only the
/// candidates that share a character with a candidate of the hint reading
/// `aida` (exact headword match in every dictionary), in their order. This
/// applies only when the part before the first hint key starts with an
/// uppercase letter, has no okurigana and has kana; any other input converts as
/// before. When no candidate stays, the body's candidates are used as they are.
/// A hint key that is not a romaji character (`+` and the like) is buffered only
/// after such a body; elsewhere it keeps its existing handling.
///
/// # Arguments
/// * `ctx` - pointer to the input context
/// * `hint_keysym` - 0 turns hints off; otherwise the keysym of the hint key,
///   which must be printable ASCII from 0x21 to 0x7E other than a digit, a
///   letter, `-`, `/` or `>`
///
/// A hint key equal to the sticky shift key of `sekka_context_set_key_options`
/// is not in effect (sticky shift keeps the key), whichever is called last. A
/// new context starts as if called with 0. Nothing else changes: the romaji
/// typed so far, the candidates, a held Space and a pending sticky key stay, and
/// the key in effect at the next Ctrl-J decides.
///
/// # Returns
/// 1 when the value was applied (0 included). 0 for a NULL pointer or on panic.
/// 0 also when `hint_keysym` is not accepted: hints are then turned off.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_set_hint_key(
    ctx: *mut SekkaContextFfi,
    hint_keysym: u32,
) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        set_hint_keysym(ctx, hint_keysym)
    }))
    .unwrap_or(0)
}

/// The body of `sekka_context_set_hint_key`
fn set_hint_keysym(ctx: &mut SekkaContextFfi, hint_keysym: u32) -> c_int {
    let valid = hint_keysym == 0 || is_valid_hint_keysym(hint_keysym);
    ctx.hint_keysym = if valid { hint_keysym } else { 0 };
    ctx.apply_hint_key();
    if valid {
        1
    } else {
        0
    }
}

/// Sets the keys that pick a candidate in the candidate window (M013, ddskk's
/// `skk-henkan-show-candidates-keys`)
///
/// While the candidate window is open, an unmodified press of one of these keys
/// commits the candidate at that key's position on the shown page (not
/// forwarded); a position with no candidate consumes the key and does nothing.
/// The order of the characters is the order of the labels, and their number is
/// the page size: the trigger, Ctrl-J and Ctrl-N move to the head of the next
/// page and Ctrl-P to the head of the previous page, so the frontend shows the
/// page starting at `(index / len) * len`, where `index` is
/// `sekka_context_get_candidate_index` and `len` the number of keys. The page
/// functions (`sekka_context_get_page_start`, `sekka_context_get_page_label`
/// and the rest) give that page and its labels from these keys, so the frontend
/// need not keep its own copy.
///
/// # Arguments
/// * `ctx` - pointer to the input context
/// * `keys` - NUL-terminated ASCII string of 1 to 10 characters, each a
///   lowercase letter (`a`-`z`) or a digit (`0`-`9`), with no repeats
///
/// A new context starts as if called with `"asdfjkl"`. Nothing else changes: the
/// romaji typed so far, the candidates and the selected index stay. Also applies
/// to every word-registration step in progress.
///
/// # Returns
/// 1 when the keys were applied. 0 for a NULL `ctx` or `keys`, a value that is
/// not accepted, or on panic; the previous keys then stay in effect.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
/// `keys` must be NULL or point to a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_set_selection_keys(
    ctx: *mut SekkaContextFfi,
    keys: *const c_char,
) -> c_int {
    if ctx.is_null() || keys.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        let bytes = unsafe { CStr::from_ptr(keys) }.to_bytes();
        set_selection_keys_if(ctx, bytes, is_valid_selection_keys)
    }))
    .unwrap_or(0)
}

/// Sets the keys that pick a candidate in the candidate window, symbols
/// included
///
/// The same as `sekka_context_set_selection_keys`, except for the characters
/// it accepts: besides the lowercase letters and the digits, any printable
/// ASCII symbol (0x21 to 0x7E other than a letter or a digit) may be a
/// selection key, such as `;` in `"asdfjkl;"`. Every value the older function
/// accepts is accepted here too, with the same effect.
///
/// A symbol selection key picks a candidate only while the candidate window is
/// open; outside it the key keeps its usual meaning (romaji, the separator, the
/// symbol rules). While the window is open a selection key comes first:
/// - before the hint key, when they are the same character (the hint after a
///   conversion is not started; in the commit display state the hint key works
///   as before);
/// - before sticky shift and SandS, for a selection key that is not a letter: a
///   press of the sticky shift key picks a candidate instead of becoming
///   pending, a sticky key already pending is dropped without being typed, and
///   a held SandS Space counts as used (its release types nothing). A letter
///   selection key is still read as uppercase while a Space is held or a
///   sticky key is pending, as Shift + that letter would be, and so does not
///   pick a candidate. The same holds when the candidate window is that of
///   the innermost word-registration step.
///
/// A symbol typed with Shift (such as `:`) picks a candidate when it arrives
/// as that symbol's keysym, with or without the Shift bit.
///
/// # Arguments
/// * `ctx` - pointer to the input context
/// * `keys` - NUL-terminated ASCII string of 1 to 10 characters, each a
///   lowercase letter (`a`-`z`), a digit (`0`-`9`) or a printable ASCII symbol
///   other than Space, with no repeats. Uppercase letters, Space and non-ASCII
///   bytes are rejected.
///
/// # Returns
/// 1 when the keys were applied. 0 for a NULL `ctx` or `keys`, a value that is
/// not accepted, or on panic; the previous keys then stay in effect.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
/// `keys` must be NULL or point to a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_set_selection_keys_v2(
    ctx: *mut SekkaContextFfi,
    keys: *const c_char,
) -> c_int {
    if ctx.is_null() || keys.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        let bytes = unsafe { CStr::from_ptr(keys) }.to_bytes();
        set_selection_keys_if(ctx, bytes, is_valid_selection_keys_with_symbols)
    }))
    .unwrap_or(0)
}

/// The body of both selection-key setters: applies `bytes` when `accepts`
/// accepts it, and returns 1, or returns 0 and changes nothing
fn set_selection_keys_if(
    ctx: &mut SekkaContextFfi,
    bytes: &[u8],
    accepts: fn(&[u8]) -> bool,
) -> c_int {
    if !accepts(bytes) {
        return 0;
    }
    // Accepted keys are ASCII, so this never fails.
    let Ok(keys) = std::str::from_utf8(bytes) else {
        return 0;
    };
    ctx.ctx.set_selection_keys(keys);
    1
}

/// Frees a string allocated for the C side
///
/// Used to free string pointers returned by `sekka_context_get_preedit`,
/// `sekka_context_poll_output` and friends.
/// Passing a NULL pointer does nothing.
///
/// # Safety
/// `str_ptr` must be NULL or an unfreed string returned by this library.
#[no_mangle]
pub unsafe extern "C" fn sekka_free_string(str_ptr: *mut c_char) {
    if str_ptr.is_null() {
        return;
    }
    let _ = catch_unwind(|| unsafe {
        drop(CString::from_raw(str_ptr));
    });
}

/// Returns the library version string
///
/// The returned pointer refers to static storage and must not be freed.
#[no_mangle]
pub extern "C" fn sekka_get_version() -> *const c_char {
    VERSION.as_ptr() as *const c_char
}

// ---------------------------------------------------------------------------
// T026b: key events and preedit
// ---------------------------------------------------------------------------

/// Processes a key event
///
/// # Arguments
/// * `ctx` - pointer to the input context
/// * `keysym` - the X11 key symbol value
///   For a key held with Alt but neither Ctrl nor Super, the caller (fcitx5-sekka)
///   passes the unnormalized keysym (`KeyEvent::rawKey()`), so `Alt+d` arrives as `d`
///   and `Alt+Shift+d` as `D` (D-185/D-186). Every other key is normalized, and a
///   letter held with Ctrl arrives uppercase (`ctrl_letter`).
/// * `modifiers` - the modifier key bitmask: Shift `0x1`, Ctrl `0x4`, Alt `0x8`,
///   Super `0x40`. Shift is read only to keep a Shift+Space out of SandS (M010).
/// * `is_release` - non-zero for a key release. The frontend passes every press
///   and release except lone modifier keys (M010).
///
/// M010: SandS and sticky shift (`sekka_context_set_key_options`) rewrite the key
/// before the handling below. An unmodified Space press is held under SandS and
/// its auto-repeat is swallowed; a letter `a`-`z` pressed while it is held is
/// handled as uppercase. Released without another key in between, the Space acts
/// as the trigger (`sekka_context_trigger`) when it is a trigger key and as an
/// unmodified Space press otherwise; when that is not consumed the forward flag is
/// set so the frontend forwards a Space press. The sticky shift key is held until
/// the next press: a letter is handled as uppercase, the sticky key again types it
/// once, BackSpace cancels it, and any other key types it before that key. With
/// both features disabled every release returns 0 and changes nothing.
///
/// # Returns
/// Returns 1 when the event was consumed and 0 when it was ignored.
/// Returns 0 for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_process_key_event(
    ctx: *mut SekkaContextFfi,
    keysym: u32,
    modifiers: u32,
    is_release: c_int,
) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        process_key_event(ctx, keysym, modifiers, is_release != 0)
    }))
    .unwrap_or(0)
}

/// The body of `sekka_context_process_key_event`
fn process_key_event(
    ctx: &mut SekkaContextFfi,
    keysym: u32,
    modifiers: u32,
    is_release: bool,
) -> c_int {
    if is_release {
        return process_release(ctx, keysym);
    }

    // Initialize the forward flag for this event (never carry over the previous one).
    ctx.forward_key = false;

    // A lone modifier key press counts as unconsumed and changes no state, no
    // buffer and no last commit (so that Shift + a letter, or Ctrl then J, work).
    if is_modifier_keysym(keysym) {
        return 0;
    }

    // A selection key that is not a letter comes before SandS and sticky
    // shift while the candidate window is open (see
    // `sekka_context_set_selection_keys_v2`).
    if selection_key_comes_first(&ctx.ctx, keysym, modifiers) {
        ctx.keys.yield_to_selection();
        return process_press(ctx, keysym, modifiers & !MOD_SHIFT);
    }

    // M010: SandS and sticky shift rewrite the press first. With both
    // disabled this is always `Process` with the same keysym and no sticky
    // key; only the Shift bit is removed, which nothing below reads.
    match ctx.keys.press(keysym, modifiers) {
        PressAction::Consume => 1,
        PressAction::Process {
            sticky,
            keysym,
            modifiers,
        } => {
            let typed = match sticky {
                Some(sticky) => type_sticky_key(ctx, sticky),
                None => false,
            };
            let consumed = process_press(ctx, keysym, modifiers);
            if typed && consumed == 0 {
                ctx.forward_key = true;
                1
            } else {
                consumed
            }
        }
    }
}

/// Whether this press is a candidate window selection key that is handled
/// before SandS and sticky shift rewrite it
///
/// True when the active step (the innermost word-registration step while
/// registering) is in the Selecting state, the press has no Ctrl, Alt or Super
/// (Shift is allowed, for a symbol typed with Shift), and `keysym` is one of
/// that step's selection keys and not an ASCII letter. A letter is left to
/// SandS and sticky shift, which read it as uppercase only while a Space is
/// held or a sticky key is pending; otherwise it reaches the candidate window
/// unchanged.
fn selection_key_comes_first(ctx: &SekkaContext, keysym: u32, modifiers: u32) -> bool {
    let active = ctx.active();
    active.state() == ConversionState::Selecting
        && (modifiers & (MOD_CTRL | MOD_ALT | MOD_SUPER)) == 0
        && !(keysym < 0x80 && (keysym as u8).is_ascii_alphabetic())
        && is_selection_keysym(active.selection_keys(), keysym)
}

/// The existing handling of one key press, after SandS and sticky shift
///
/// `modifiers` carries no Shift bit.
fn process_press(ctx: &mut SekkaContextFfi, keysym: u32, modifiers: u32) -> c_int {
    // D-231 (Phase 16): Ctrl-G closes the real-time guide window in every state -
    // with romaji (committed and forwarded, D-03), while reselecting (cancel,
    // D-09), while registering (cancel the step, D-174) and with nothing at all
    // (passed through). Only the guide is touched here; what the key itself does
    // below is unchanged. Same modifier rule as the existing cancel: Ctrl without
    // Alt or Super.
    if (modifiers & MOD_CTRL) != 0
        && (modifiers & (MOD_ALT | MOD_SUPER)) == 0
        && ctrl_letter(keysym, b'g')
    {
        ctx.ctx.stop_guide();
    }
    // The always-on guide keeps the last guide while a consonant waits for its
    // vowel, counted from the last key.
    ctx.ctx.note_key_at(Instant::now());

    // #9: the notice left by the last Ctrl-X stays until this key, and while
    // Ctrl-X waits for a selection key or for Enter / Esc every key goes to it.
    ctx.ctx.clear_purge_notice();
    if ctx.ctx.is_purging() {
        handle_purge_key(&mut ctx.ctx, keysym, modifiers);
        return 1;
    }

    // Phase 10: while registering, every key is consumed by the
    // registration mode itself (REG-02 - nothing is ever forwarded to the
    // application from here). `handle_registration_key` routes to the
    // innermost step's context and calls `absorb_registration_output`
    // itself before returning (D-178), pulling whatever that step just
    // committed up into its parent's draft.
    if ctx.ctx.is_registering() {
        handle_registration_key(&mut ctx.ctx, keysym, modifiers);
        return 1;
    }

    route_key(&mut ctx.ctx, &mut ctx.forward_key, keysym, modifiers, true)
}

/// Handles a key while Ctrl-X waits for a selection key or for Enter / Esc (#9)
///
/// Every key is consumed. Esc and Ctrl-G stop the deletion. While asking,
/// Enter, KP_Enter and Ctrl-M delete the candidate. While picking, a selection
/// key names the candidate to delete, and Ctrl-J, Ctrl-N and Ctrl-P move the
/// page as in the candidate window. Any other key (Alt or Super held
/// included) changes nothing, so a stray key never commits or deletes.
fn handle_purge_key(ctx: &mut SekkaContext, keysym: u32, modifiers: u32) {
    let ctrl = (modifiers & MOD_CTRL) != 0;
    if (modifiers & (MOD_ALT | MOD_SUPER)) != 0 {
        return;
    }
    if (!ctrl && keysym == 0xFF1B) || (ctrl && ctrl_letter(keysym, b'g')) {
        ctx.cancel_purge();
        return;
    }
    if ctx.is_picking_purge_target() {
        if ctrl {
            if ctrl_letter(keysym, b'j') || ctrl_letter(keysym, b'n') {
                ctx.next_page();
            } else if ctrl_letter(keysym, b'p') {
                ctx.prev_page();
            }
        } else if is_selection_keysym(ctx.selection_keys(), keysym) {
            ctx.pick_purge_target(keysym as u8 as char);
        }
        return;
    }
    if (!ctrl && (keysym == 0xFF0D || keysym == 0xFF8D)) || (ctrl && ctrl_letter(keysym, b'm')) {
        ctx.confirm_purge();
    }
}

/// Types a sticky shift key as itself, before the key that resolved it (M010)
///
/// The key goes through the ordinary press handling. When that would leave it
/// unconsumed or ask for it to be forwarded, the character is committed as text
/// instead, since the application never sees this key event. Returns true (the
/// key event is consumed).
fn type_sticky_key(ctx: &mut SekkaContextFfi, sticky: u32) -> bool {
    let consumed = process_press(ctx, sticky, 0);
    if consumed == 0 || ctx.forward_key {
        ctx.forward_key = false;
        ctx.ctx.commit_alt_passthrough_char(sticky as u8 as char);
    }
    true
}

/// The handling of one conversion trigger (the body of `sekka_context_trigger`)
fn process_trigger(ctx: &mut SekkaContextFfi) -> c_int {
    // D-230 (Phase 16): every trigger key restarts the 30-second real-time guide
    // window, whether or not it is consumed - including a pass-through with an
    // empty buffer, a lone held `/`, reselection and conversion inside word
    // registration.
    ctx.ctx.extend_guide();
    ctx.ctx.note_key_at(Instant::now());

    // #9: as in `process_press`. While picking the candidate to delete the
    // trigger moves to the next page, as it does in the candidate window;
    // while asking it does nothing.
    ctx.ctx.clear_purge_notice();
    if ctx.ctx.is_purging() {
        if ctx.ctx.is_picking_purge_target() {
            ctx.ctx.next_page();
        }
        return 1;
    }

    // Phase 10: while registering, the trigger is just an ordinary key
    // routed to the innermost step (Ctrl-J conversion inside the word
    // being assembled, REG-02) and always consumed - never forwarded.
    if ctx.ctx.is_registering() {
        ctx.ctx.active_mut().process_key('\0', true);
        ctx.ctx.absorb_registration_output();
        return 1;
    }

    if ctx.ctx.process_key('\0', true) {
        1
    } else {
        0
    }
}

/// Handles a key release (M010)
///
/// Only the release of a Space held for SandS does anything. With SandS and
/// sticky shift both disabled every release returns 0 and changes nothing.
fn process_release(ctx: &mut SekkaContextFfi, keysym: u32) -> c_int {
    if ctx.keys.is_inactive() {
        return 0;
    }
    match ctx.keys.release(keysym) {
        ReleaseAction::Ignore => 0,
        ReleaseAction::Consume => {
            ctx.forward_key = false;
            1
        }
        ReleaseAction::SpaceTap { sticky, trigger } => {
            ctx.forward_key = false;
            if let Some(sticky) = sticky {
                type_sticky_key(ctx, sticky);
            }
            let consumed = if trigger {
                process_trigger(ctx)
            } else {
                process_press(ctx, 0x20, 0)
            };
            // The Space press itself was consumed when it arrived; when what it
            // stands for is not consumed, ask the frontend to forward it.
            if consumed == 0 {
                ctx.forward_key = true;
            }
            // A frontend that cannot send a key press after the fact
            // (`sekka_context_set_release_forward_as_text`) gets the Space as
            // committed text instead, after whatever was committed before it.
            if ctx.forward_key && ctx.release_forward_as_text {
                ctx.forward_key = false;
                ctx.ctx.commit_alt_passthrough_char(' ');
            }
            1
        }
    }
}

/// Takes whether the raw key of the previous key event should be forwarded to the
/// application (D-03)
///
/// After emitting the committed output and updating the preedit, the caller
/// (fcitx5-sekka) forwards the raw key of that key event only when this returns 1.
/// Taking the value resets it to 0. Returns 0 for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_take_forward_key(ctx: *mut SekkaContextFfi) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        if ctx.forward_key {
            ctx.forward_key = false;
            1
        } else {
            0
        }
    }))
    .unwrap_or(0)
}

/// Gets the preedit string
///
/// While registering (Phase 10), returns `registration_word()` instead - the
/// word being assembled in the popup (D-170). The application's own preedit
/// during registration is `sekka_context_get_registration_reading` instead.
///
/// While a sticky shift key is pending (M010), its character is inserted at the
/// cursor (`sekka_context_get_preedit_cursor_pos`).
///
/// The caller is responsible for freeing the returned pointer with `sekka_free_string`.
/// Returns NULL for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_preedit(ctx: *mut SekkaContextFfi) -> *mut c_char {
    if ctx.is_null() {
        return ptr::null_mut();
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        match CString::new(preedit_text(ctx)) {
            Ok(cstr) => cstr.into_raw(),
            Err(_) => ptr::null_mut(),
        }
    }))
    .unwrap_or(ptr::null_mut())
}

/// The string `sekka_context_get_preedit` returns
fn preedit_text(ctx: &SekkaContextFfi) -> String {
    let mut preedit = ctx
        .ctx
        .registration_word()
        .unwrap_or_else(|| ctx.ctx.get_preedit().to_string());
    // M010: a pending sticky shift key is shown at the cursor.
    if let Some(sticky) = ctx.keys.pending_sticky_char() {
        let pos = preedit_cursor_byte_pos(&ctx.ctx).min(preedit.len());
        if preedit.is_char_boundary(pos) {
            preedit.insert(pos, sticky);
        } else {
            preedit.push(sticky);
        }
    }
    preedit
}

/// Gets the cursor position within the preedit
///
/// Returns the cursor position in bytes within the string
/// `sekka_context_get_preedit` returns. While a sticky shift key is pending
/// (M010), the position is right after that key. While registering, this is the
/// display cursor inside `registration_word()`: the UTF-8 byte offset right
/// after the part of the word before the cursor and the inner step's own
/// preedit (`SekkaContext::registration_cursor_byte_pos`).
/// Returns 0 for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_preedit_cursor_pos(ctx: *mut SekkaContextFfi) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        let pos = preedit_cursor_byte_pos(&ctx.ctx);
        // M010: the cursor sits after a pending sticky shift key.
        let sticky_len = ctx.keys.pending_sticky_char().map_or(0, char::len_utf8);
        (pos + sticky_len) as c_int
    }))
    .unwrap_or(0)
}

/// Gets where the part being typed or converted starts in the word being
/// registered (#7)
///
/// While registering, `sekka_context_get_preedit` is the word being assembled
/// in the innermost step. Its part from the returned UTF-8 byte offset up to
/// `sekka_context_get_preedit_cursor_pos` is that step's own preedit (romaji
/// being typed, a pending sticky shift key, or the staged or reselected
/// candidate); the rest of the word is already assembled. The two offsets are
/// equal when nothing is being typed or converted. Returns -1 when not
/// registering, for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_registration_segment_start(
    ctx: *mut SekkaContextFfi,
) -> c_int {
    if ctx.is_null() {
        return -1;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        ctx.ctx
            .registration_segment_start_byte()
            .map_or(-1, |start| start as c_int)
    }))
    .unwrap_or(-1)
}

/// The cursor's byte offset in the preedit, before a pending sticky shift key is
/// added (`registration_cursor_byte_pos` while registering, else the end)
fn preedit_cursor_byte_pos(ctx: &SekkaContext) -> usize {
    match ctx.registration_cursor_byte_pos() {
        Some(pos) => pos,
        None => ctx.get_preedit().len(),
    }
}

/// Polls for a committed output string
///
/// Takes one committed string out of the output queue. Returns NULL when the queue
/// is empty.
/// The caller is responsible for freeing the returned pointer with `sekka_free_string`.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_poll_output(ctx: *mut SekkaContextFfi) -> *mut c_char {
    if ctx.is_null() {
        return ptr::null_mut();
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        match ctx.ctx.poll_output() {
            Some(output) => match CString::new(output) {
                Ok(cstr) => cstr.into_raw(),
                Err(_) => ptr::null_mut(),
            },
            None => ptr::null_mut(),
        }
    }))
    .unwrap_or(ptr::null_mut())
}

// ---------------------------------------------------------------------------
// T026c: dictionary management
// ---------------------------------------------------------------------------

// --- Dictionary error codes (D-64) ---
//
// These hold the same numeric values as the hand-written enum in
// `fcitx5-sekka/src/sekka.h`. Changing only one side would still compile against
// the old signature, so the two must be synchronized by hand whenever a value
// changes (02.1-RESEARCH.md Pitfall 1).

/// Success
pub const SEKKA_DICT_OK: c_int = 0;
/// Invalid argument (a NULL path, a non-UTF-8 path, and so on)
pub const SEKKA_DICT_ERROR_INVALID_ARG: c_int = 1;
/// The dictionary file was not found (`DictError::NotFound`)
pub const SEKKA_DICT_ERROR_NOT_FOUND: c_int = 2;
/// The dictionary file cannot be opened (permissions and so on, `DictError::IoError`)
pub const SEKKA_DICT_ERROR_UNREADABLE: c_int = 3;
/// The dictionary file is corrupt (`DictError::CorruptFormat`)
pub const SEKKA_DICT_ERROR_CORRUPT: c_int = 4;
/// Any other error
pub const SEKKA_DICT_ERROR_OTHER: c_int = 5;

/// The single place where a `DictError` is mapped to an integer code for the C ABI.
///
/// This table is never scattered outside `capi.rs` (the C++ side only interprets numbers).
fn dict_error_code(e: &DictError) -> c_int {
    match e {
        DictError::NotFound(_) => SEKKA_DICT_ERROR_NOT_FOUND,
        DictError::IoError(_) => SEKKA_DICT_ERROR_UNREADABLE,
        DictError::CorruptFormat(_) => SEKKA_DICT_ERROR_CORRUPT,
        DictError::BackendError(_)
        | DictError::SerializationError(_)
        | DictError::ReadOnlyViolation => SEKKA_DICT_ERROR_OTHER,
    }
}

/// Opens a file dictionary (read-only) and reports the error kind on failure
///
/// Opens the immutable-format (`ImmutableFileDict`) master dictionary at the given path.
/// Writes the three kinds of dictionary load failure (missing / unopenable /
/// corrupt) into `out_error` (D-64, the detection side of SC6).
///
/// # Arguments
/// * `path` - path of the dictionary file (a NUL-terminated UTF-8 string)
/// * `encoding` - encoding name (currently ignored; reserved for future use)
/// * `out_error` - where to write the error kind; nothing is written when NULL
///
/// # Returns
/// A dictionary handle, or NULL on failure.
/// The caller is responsible for freeing it with `sekka_free_dictionary`.
///
/// # Safety
/// `path` must be NULL or point to a valid NUL-terminated string.
/// `out_error` must be NULL or point to a writable `c_int`.
#[no_mangle]
pub unsafe extern "C" fn sekka_file_dict_new_with_error(
    path: *const c_char,
    _encoding: *const c_char,
    out_error: *mut c_int,
) -> *mut SekkaDictionaryFfi {
    // Writing it outside the closure (outside catch_unwind) means every failure
    // path that returns early (the NULL check, non-UTF-8, a panic) writes it in
    // exactly one place.
    let write_error = |code: c_int| {
        if !out_error.is_null() {
            unsafe {
                *out_error = code;
            }
        }
    };
    if path.is_null() {
        write_error(SEKKA_DICT_ERROR_INVALID_ARG);
        return ptr::null_mut();
    }
    let result = catch_unwind(std::panic::AssertUnwindSafe(|| {
        let path_str = unsafe { CStr::from_ptr(path) };
        let path_str = match path_str.to_str() {
            Ok(s) => s,
            Err(_) => return Err(SEKKA_DICT_ERROR_INVALID_ARG),
        };
        match ImmutableFileDict::open(path_str) {
            Ok(dict) => {
                let ffi = Box::new(SekkaDictionaryFfi {
                    dict: Arc::new(dict),
                });
                Ok(Box::into_raw(ffi))
            }
            Err(e) => Err(dict_error_code(&e)),
        }
    }));
    match result {
        Ok(Ok(ptr)) => {
            write_error(SEKKA_DICT_OK);
            ptr
        }
        Ok(Err(code)) => {
            write_error(code);
            ptr::null_mut()
        }
        Err(_) => {
            // Spell out `out_error` even when a panic drops us into the `unwrap_or` equivalent.
            write_error(SEKKA_DICT_ERROR_OTHER);
            ptr::null_mut()
        }
    }
}

/// Opens a file dictionary (read-only)
///
/// Opens the immutable-format (`ImmutableFileDict`) master dictionary at the given path.
/// Use `sekka_file_dict_new_with_error` when the error kind is needed.
///
/// # Arguments
/// * `path` - path of the dictionary file (a NUL-terminated UTF-8 string)
/// * `encoding` - encoding name (currently ignored; reserved for future use)
///
/// # Returns
/// A dictionary handle, or NULL on failure.
/// The caller is responsible for freeing it with `sekka_free_dictionary`.
///
/// # Safety
/// `path` must be NULL or point to a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn sekka_file_dict_new(
    path: *const c_char,
    encoding: *const c_char,
) -> *mut SekkaDictionaryFfi {
    unsafe { sekka_file_dict_new_with_error(path, encoding, ptr::null_mut()) }
}

/// Opens a user dictionary (read-write)
///
/// Opens the sled-backed user dictionary at the given path. The database is
/// created when the path does not exist.
///
/// # Arguments
/// * `path` - path of the dictionary file (a NUL-terminated UTF-8 string)
/// * `encoding` - encoding name (currently ignored; reserved for future use)
///
/// # Returns
/// A dictionary handle, or NULL on failure.
/// The caller is responsible for freeing it with `sekka_free_dictionary`.
///
/// # Safety
/// `path` must be NULL or point to a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn sekka_user_dict_new(
    path: *const c_char,
    _encoding: *const c_char,
) -> *mut SekkaDictionaryFfi {
    if path.is_null() {
        return ptr::null_mut();
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let path_str = unsafe { CStr::from_ptr(path) };
        let path_str = match path_str.to_str() {
            Ok(s) => s,
            Err(_) => return ptr::null_mut(),
        };
        match UserDict::open(path_str) {
            Ok(dict) => {
                let ffi = Box::new(SekkaDictionaryFfi {
                    dict: Arc::new(dict),
                });
                Box::into_raw(ffi)
            }
            Err(_) => ptr::null_mut(),
        }
    }))
    .unwrap_or(ptr::null_mut())
}

/// Frees a dictionary handle
///
/// Passing a NULL pointer does nothing.
/// It must not be called more than once for the same pointer (undefined behaviour).
///
/// # Safety
/// `dict` must be NULL or an unfreed pointer returned by `sekka_file_dict_new` / `sekka_user_dict_new`.
/// After the call, `dict` is invalid.
#[no_mangle]
pub unsafe extern "C" fn sekka_free_dictionary(dict: *mut SekkaDictionaryFfi) {
    if dict.is_null() {
        return;
    }
    let _ = catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        drop(Box::from_raw(dict));
    }));
}

/// Saves a single dictionary handle to disk (D-102)
///
/// `sekka_context_save_dictionaries` requires a `SekkaContextFfi*` (an input
/// context), so if no input context exists at the moment fcitx5 calls
/// `AddonInstance::save()`, there is nothing to walk and nothing gets saved
/// (RESEARCH Assumptions Log A1). `SekkaEngine` always holds the dictionary handle
/// (`userDict_`) itself, so a per-handle API like this one can save regardless of
/// whether an input context exists. For a read-only dictionary handle it safely
/// returns 0 thanks to the default implementation of `Dictionary::save()`
/// (`Ok(())`). Both are kept because `sekka_context_save_dictionaries` is a public
/// API the C ABI contract (`libsekka-capi.md:242-243`) already promises and D-102
/// decided to honour that contract. Panics on the Rust side are caught with
/// `catch_unwind` and turned into a non-zero return rather than propagated to the
/// C++ side.
///
/// # Safety
/// `dict` must be NULL or an unfreed pointer returned by `sekka_file_dict_new` / `sekka_user_dict_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_dictionary_save(dict: *mut SekkaDictionaryFfi) -> c_int {
    if dict.is_null() {
        return 1;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let dict = unsafe { &*dict };
        match dict.dict.save() {
            Ok(()) => 0,
            Err(_) => 1,
        }
    }))
    .unwrap_or(1)
}

/// Sets the dictionary list of a context
///
/// Any previously set dictionary list is replaced. Dictionaries are shared with the
/// context, so the same dictionary handle can be set on several contexts. A `count`
/// of 0 empties the dictionary list.
///
/// # Arguments
/// * `ctx` - pointer to the input context
/// * `dicts` - array of pointers to dictionary handles (may be NULL when `count` is 0)
/// * `count` - number of elements in the array
///
/// # Note
/// Ownership of the dictionary handles stays with the caller, who frees them with
/// `sekka_free_dictionary` once they are no longer needed. The context keeps
/// referring to the dictionaries after that, and a dictionary itself is closed when
/// its last reference disappears.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
/// `dicts` must be NULL or point to an array of `count` elements.
/// Each element must be NULL or an unfreed dictionary handle.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_set_dictionaries(
    ctx: *mut SekkaContextFfi,
    dicts: *mut *mut SekkaDictionaryFfi,
    count: c_int,
) {
    if ctx.is_null() || count < 0 || (dicts.is_null() && count > 0) {
        return;
    }
    let _ = catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        let dict_ptrs: &[*mut SekkaDictionaryFfi] = if count == 0 {
            &[]
        } else {
            unsafe { slice::from_raw_parts(dicts, count as usize) }
        };

        let dict_list = dict_ptrs
            .iter()
            .filter(|p| !p.is_null())
            .map(|&p| Arc::clone(unsafe { &(*p).dict }))
            .collect();

        ctx.ctx.reset();
        ctx.ctx.set_dictionaries(dict_list);
    }));
}

// ---------------------------------------------------------------------------
// Candidate list operations (US2)
// ---------------------------------------------------------------------------

/// Returns the current number of candidates
///
/// While registering (Phase 10, REG-02), follows the innermost step
/// (`active()`) - the frozen outer step's own candidates (if any) are never
/// visible during registration (D-170).
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_candidate_count(ctx: *mut SekkaContextFfi) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        ctx.ctx.active().get_candidates().len() as c_int
    }))
    .unwrap_or(0)
}

/// Gets the candidate list
///
/// # Returns
/// The number of slots written into `candidates`. A candidate containing a NUL byte
/// (where `CString::new` fails) gets NULL written into its slot, but that slot is
/// still counted (folded todo / 01.2-REVIEW WR-01 -> 01.4-REVIEW WR-01). The caller
/// must pass this number straight to `sekka_free_candidate_list`. It means something
/// different from `sekka_context_get_candidate_count` (the total number of
/// candidates, which ignores `offset`/`max_count`).
///
/// While registering (Phase 10, REG-02), follows the innermost step
/// (`active()`) - the frozen outer step's own candidates (if any) are never
/// visible during registration (D-170).
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
/// `candidates` must be NULL or point to an array with at least `max_count` writable elements.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_candidates(
    ctx: *mut SekkaContextFfi,
    candidates: *mut *mut c_char,
    max_count: c_int,
    offset: c_int,
) -> c_int {
    if ctx.is_null() || candidates.is_null() || max_count <= 0 || offset < 0 {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        let cands = ctx.ctx.active().get_candidates();
        let offset = offset as usize;
        let max_count = max_count as usize;
        let out = unsafe { slice::from_raw_parts_mut(candidates, max_count) };
        let mut count = 0;
        for i in 0..max_count {
            if offset + i >= cands.len() {
                break;
            }
            if let Ok(cstr) = CString::new(cands[offset + i].display.clone()) {
                out[i] = cstr.into_raw();
                count += 1;
            } else {
                // A candidate containing a NUL byte gets NULL written, but it is
                // still a written slot, so it counts (keeping this in step with the
                // range sekka_free_candidate_list walks; folded todo / SC7).
                out[i] = ptr::null_mut();
                count += 1;
            }
        }
        count as c_int
    }))
    .unwrap_or(0)
}

/// Selects the candidate at the given index
///
/// While registering (Phase 10, REG-02), follows the innermost step
/// (`active_mut()`) - selection during registration walks the innermost
/// step's own candidate window, never the frozen outer step's.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_select_candidate(ctx: *mut SekkaContextFfi, index: c_int) {
    if ctx.is_null() || index < 0 {
        return;
    }
    let _ = catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        select_candidate_at(ctx, index);
    }));
}

/// The body of `sekka_context_select_candidate` (`index` is not negative)
///
/// Returns false, changing nothing, when the innermost step is not reselecting
/// or `index` is past its last candidate; true otherwise.
fn select_candidate_at(ctx: &mut SekkaContextFfi, index: c_int) -> bool {
    let active = ctx.ctx.active_mut();
    // `next_candidate` / `prev_candidate` return without doing anything when
    // `state != Selecting`. Entering the loop below with a non-empty candidate
    // list while `state != Selecting` would therefore leave `candidate_index`
    // frozen forever and freeze all of fcitx5 (01.2-REVIEW WR-02). Unless this
    // invariant is written into the code, it will be hit the moment the C++ side
    // starts calling this function for click selection in the candidate window.
    if active.state() != ConversionState::Selecting {
        return false;
    }
    let count = active.get_candidates().len() as i32;
    if index >= count {
        return false;
    }
    // A second brake. `next_candidate` / `prev_candidate` wrap around at the end
    // and the start, so any target index is reached in at most `count` steps.
    // Even if the guard above is broken later, this loop always terminates.
    let mut steps_left = count;
    while active.get_candidate_index() != index && steps_left > 0 {
        if active.get_candidate_index() < index {
            active.next_candidate();
        } else {
            active.prev_candidate();
        }
        steps_left -= 1;
    }
    true
}

/// Commits, in place, the selected candidate or the candidate shown in the preedit
/// in the commit display state (D-15)
///
/// In the Selecting state the selected candidate is moved into the commit display
/// state and then committed; in the commit display state it is committed as it is
/// (delegated to `finalize_staged`).
///
/// While registering (Phase 10, REG-02 / D-116 / D-173 / D-175), follows the
/// innermost step: `finalize_staged()` runs on `active_mut()` instead of the
/// outer context, so a click on an inner candidate (`SekkaCandidateList`'s
/// `selectAt`, C++ side unmodified) goes into the word being assembled - the
/// same as Ctrl-M in that candidate window (M013) - and never reaches the
/// application. `absorb_registration_output()` then pulls whatever that step
/// just committed up into its parent's `draft`, exactly like every other
/// registration-mode key event. Outside registration `absorb_registration_output`
/// is a no-op, so this stays identical to the pre-Phase-10 behaviour. The
/// explicit-reset (`SekkaState::reset(true)`) handling of D-181 is
/// `sekka_context_finalize_for_reset` (a later plan) - not this function.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_confirm_candidate(ctx: *mut SekkaContextFfi) {
    if ctx.is_null() {
        return;
    }
    let _ = catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        ctx.ctx.active_mut().finalize_staged();
        ctx.ctx.absorb_registration_output();
    }));
}

/// Gets the index of the selected candidate
///
/// Returns -1 when nothing is selected, for a NULL pointer, or on panic.
///
/// While registering (Phase 10, REG-02), follows the innermost step
/// (`active()`).
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_candidate_index(ctx: *mut SekkaContextFfi) -> c_int {
    if ctx.is_null() {
        return -1;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        ctx.ctx.active().get_candidate_index()
    }))
    .unwrap_or(-1)
}

// ---------------------------------------------------------------------------
// Word registration (Phase 10)
// ---------------------------------------------------------------------------

/// Commits what the application shows before an explicit reset or an input
/// method switch (D-15 / D-181)
///
/// `SekkaState::reset(true)` calls this instead of `sekka_context_confirm_candidate`
/// (fcitx5-sekka's own C++ wiring, Task 2 of this plan). `sekka_context_confirm_candidate`
/// keeps its role as the click path of the candidate window (D-116). During word
/// registration, `finalize_for_reset` commits only the outermost step's reading -
/// the application's input position never shows more than that (D-170) - and
/// discards every registration step, nested or not: the word being assembled and
/// the candidate staged before Ctrl-R are neither committed nor registered.
/// Outside registration this is identical to `sekka_context_confirm_candidate`
/// (`finalize_staged`, D-15 unchanged). A real focus loss (D-14/D-180) never calls
/// this - only `sekka_context_reset` runs, which discards the registration session
/// the same way but commits nothing at all.
///
/// Passing a NULL pointer does nothing.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_finalize_for_reset(ctx: *mut SekkaContextFfi) {
    if ctx.is_null() {
        return;
    }
    let _ = catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        ctx.ctx.finalize_for_reset();
    }));
}

/// Returns whether word registration is active (D-170)
///
/// Returns 0 (not registering) for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_is_registering(ctx: *mut SekkaContextFfi) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        if ctx.ctx.is_registering() {
            1
        } else {
            0
        }
    }))
    .unwrap_or(0)
}

/// Gets the outermost registration step's typed reading (D-168/D-170)
///
/// For the application's own input position (client preedit): just the
/// reading, with no label and no inner-step content. For okuri-ari input the
/// stem and the okurigana are joined by `*` (`KaKu` -> 「か*く」). Returns an empty string
/// (not NULL) when not registering. The caller is responsible for freeing the
/// returned pointer with `sekka_free_string`. Returns NULL for a NULL pointer
/// or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_registration_reading(
    ctx: *mut SekkaContextFfi,
) -> *mut c_char {
    if ctx.is_null() {
        return ptr::null_mut();
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        let reading = ctx.ctx.registration_reading().unwrap_or("").to_string();
        match CString::new(reading) {
            Ok(cstr) => cstr.into_raw(),
            Err(_) => ptr::null_mut(),
        }
    }))
    .unwrap_or(ptr::null_mut())
}

/// Gets the registration popup's label (`registration_prompt()`, D-170)
///
/// For the popup's auxUp: every nested step's reading followed by "登録 ".
/// Returns an empty string (not NULL) when not registering. The caller is
/// responsible for freeing the returned pointer with `sekka_free_string`.
/// Returns NULL for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_registration_prompt(
    ctx: *mut SekkaContextFfi,
) -> *mut c_char {
    if ctx.is_null() {
        return ptr::null_mut();
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        let prompt = ctx.ctx.registration_prompt().unwrap_or_default();
        match CString::new(prompt) {
            Ok(cstr) => cstr.into_raw(),
            Err(_) => ptr::null_mut(),
        }
    }))
    .unwrap_or(ptr::null_mut())
}

/// Returns the real-time guide text for the romaji typed so far (GUIDE-01 /
/// GUIDE-04, Phase 16)
///
/// Inside the guide window this is the first candidate Ctrl-J would stage, wrapped in
/// brackets (e.g. `[日本語]`). Outside the window, in the commit display, while
/// reselecting and while registering a word it is an empty string (never NULL for a
/// valid context), and the caller shows nothing. The caller must release the returned
/// string with `sekka_free_string`. Returns NULL for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_guide(ctx: *mut SekkaContextFfi) -> *mut c_char {
    if ctx.is_null() {
        return ptr::null_mut();
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        let guide = ctx.ctx.guide_text_at(Instant::now()).unwrap_or_default();
        match CString::new(guide) {
            Ok(cstr) => cstr.into_raw(),
            Err(_) => ptr::null_mut(),
        }
    }))
    .unwrap_or(ptr::null_mut())
}

/// Returns the always-on real-time guide for the romaji typed so far
///
/// Unlike `sekka_context_get_guide` there is no window: whenever romaji is typed
/// this is the first candidate Ctrl-J would stage, wrapped in brackets (e.g.
/// `[日本語]`), with two exceptions. A first candidate that is only the typed
/// letters in another width is not shown. While a consonant waits for its vowel,
/// the guide of the input without that consonant is shown instead, until the
/// typing has stopped for a moment (`sekka_context_live_guide_change_ms` tells
/// when); then the result of the input as it is. In the commit display, while
/// reselecting, while registering a word and with nothing typed it is an empty
/// string (never NULL for a valid context), and the caller shows nothing. The
/// caller must release the returned string with `sekka_free_string`. Returns NULL
/// for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_live_guide(ctx: *mut SekkaContextFfi) -> *mut c_char {
    if ctx.is_null() {
        return ptr::null_mut();
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        let guide = ctx.ctx.live_guide_at(Instant::now()).unwrap_or_default();
        match CString::new(guide) {
            Ok(cstr) => cstr.into_raw(),
            Err(_) => ptr::null_mut(),
        }
    }))
    .unwrap_or(ptr::null_mut())
}

/// Returns what the always-on guide shows once the typing stops
///
/// The same as `sekka_context_get_live_guide` after
/// `sekka_context_live_guide_change_ms` has passed without a key, for a frontend
/// that cannot ask again then (it gets both now and switches itself). An empty
/// string when nothing is shown then. The caller must release the returned string
/// with `sekka_free_string`. Returns NULL for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_settled_guide(ctx: *mut SekkaContextFfi) -> *mut c_char {
    if ctx.is_null() {
        return ptr::null_mut();
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        let guide = ctx.ctx.settled_guide().unwrap_or_default();
        match CString::new(guide) {
            Ok(cstr) => cstr.into_raw(),
            Err(_) => ptr::null_mut(),
        }
    }))
    .unwrap_or(ptr::null_mut())
}

/// Returns the milliseconds until the always-on guide may change without a key
///
/// While a consonant waits for its vowel, the time left until the guide shows
/// the result of the input as it is; the caller asks
/// `sekka_context_get_live_guide` again then. Rounded up so that a timer armed
/// with it never fires early. 0 when the guide will not change without a key.
/// Returns 0 for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_live_guide_change_ms(ctx: *mut SekkaContextFfi) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        match ctx.ctx.live_guide_change_at(Instant::now()) {
            Some(left) => {
                // Cap before adding the rounding 1 so the addition cannot overflow.
                let capped = left.as_millis().min((c_int::MAX - 1) as u128) as c_int;
                capped + 1
            }
            None => 0,
        }
    }))
    .unwrap_or(0)
}

/// Returns the line about deleting a dictionary entry with Ctrl-X (#9)
///
/// The frontend shows it above the input (as `sekka_context_get_registration_prompt`
/// is shown), each time it redraws: the request for the selection key of the
/// candidate to delete, the question about the candidate (Enter deletes it,
/// Esc keeps it), or what the last Ctrl-X did, which stays until the next key.
/// An empty string when there is nothing to show. The caller frees the string
/// with `sekka_free_string`. Returns NULL for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_purge_prompt(ctx: *mut SekkaContextFfi) -> *mut c_char {
    if ctx.is_null() {
        return ptr::null_mut();
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        let prompt = ctx.ctx.purge_prompt().unwrap_or_default();
        match CString::new(prompt) {
            Ok(cstr) => cstr.into_raw(),
            Err(_) => ptr::null_mut(),
        }
    }))
    .unwrap_or(ptr::null_mut())
}

/// Returns the milliseconds left of the real-time guide window (GUIDE-02, Phase 16)
///
/// Rounded up so that a timer armed with it never fires before the deadline (D-229).
/// 0 when the window is closed or has run out. Returns 0 for a NULL pointer or on
/// panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_guide_remaining_ms(ctx: *mut SekkaContextFfi) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        match ctx.ctx.guide_remaining_at(Instant::now()) {
            Some(left) => {
                // Cap before adding the rounding 1 so the addition cannot overflow.
                let capped = left.as_millis().min((c_int::MAX - 1) as u128) as c_int;
                capped + 1
            }
            None => 0,
        }
    }))
    .unwrap_or(0)
}

/// Frees the memory of a candidate list
///
/// Pass the return value of `sekka_context_get_candidates` straight through as
/// `count`. NULL slots are skipped (including the NULL written for a candidate
/// containing a NUL byte, which is skipped safely; folded todo / SC7).
///
/// # Safety
/// `candidates` must be NULL or point to an array of the `count` elements
/// `sekka_context_get_candidates` wrote. Each element must be NULL or an unfreed string.
#[no_mangle]
pub unsafe extern "C" fn sekka_free_candidate_list(candidates: *mut *mut c_char, count: c_int) {
    if candidates.is_null() || count <= 0 {
        return;
    }
    let _ = catch_unwind(|| {
        let ptrs = unsafe { slice::from_raw_parts(candidates, count as usize) };
        for &p in ptrs {
            if !p.is_null() {
                unsafe {
                    drop(CString::from_raw(p));
                }
            }
        }
    });
}

/// Saves every dictionary the context refers to, to disk (D-102)
///
/// Calls `SekkaContext::save_dictionaries()` (added in `Task 1`) and returns the
/// real outcome. As the C ABI contract says (`libsekka-capi.md:242-243`), 0 means
/// success and non-zero means an error. It returns non-zero when `ctx` is NULL or
/// when any dictionary fails to save. For a context with no dictionaries set there
/// is nothing to save, so it returns 0 (a no-op success). Panics on the Rust side
/// are caught with `catch_unwind` and turned into a non-zero return rather than
/// propagated to the C++ side.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_save_dictionaries(ctx: *mut SekkaContextFfi) -> c_int {
    if ctx.is_null() {
        return 1;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        match ctx.ctx.save_dictionaries() {
            Ok(()) => 0,
            Err(_) => 1,
        }
    }))
    .unwrap_or(1)
}

// ---------------------------------------------------------------------------
// Configuration API (US3)
// ---------------------------------------------------------------------------

/// Notifies that the conversion trigger was pressed (D-110)
///
/// The trigger means three different things depending on the state:
/// - initial state with a non-empty romaji buffer: start conversion
/// - commit display state (a word was just committed): start reselection
/// - during reselection: advance to the next candidate
///
/// Those three branches are already implemented in
/// `SekkaContext::process_key(ch, is_ctrl_j=true)` (`libsekka/src/context.rs`).
/// This function only delegates the single bit of information the C++ side has -
/// "the trigger key was pressed" - as `is_ctrl_j=true`, keeping the state
/// transition branching itself inside libsekka. This mirrors how upstream
/// kiyoka/sekka binds the variable `sekka-rK-trans-key` in both `sekka-mode-map`
/// and `sekka-select-mode-map` (D-109). Deciding whether a key is the trigger
/// (matching against the KeyList with `Key::checkKeyList`) is the C++ side's job
/// (`fcitx5-sekka/src/sekka.cpp`), and this function receives nothing beyond "the
/// trigger was pressed" (the signature of `sekka_context_process_key_event` does
/// not change, D-110).
///
/// M010: a Space held for SandS counts as used (its release types nothing), and
/// a pending sticky shift key is typed as itself before converting.
///
/// # Returns
/// Returns 1 when the event was consumed and 0 when it was ignored. Returns 0 for a
/// NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_trigger(ctx: *mut SekkaContextFfi) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        trigger_key_event(ctx)
    }))
    .unwrap_or(0)
}

/// The body of `sekka_context_trigger`
fn trigger_key_event(ctx: &mut SekkaContextFfi) -> c_int {
    // Initialize the forward flag for this event (never carry over the previous
    // one; the same discipline as `sekka_context_process_key_event`). Without
    // this, the forward flag of the previous key event would survive and a
    // trigger press would deliver the raw key to the application twice.
    ctx.forward_key = false;

    // M010: a held SandS Space counts as used, and a pending sticky shift
    // key is typed as itself before converting.
    let typed = match ctx.keys.trigger() {
        Some(sticky) => type_sticky_key(ctx, sticky),
        None => false,
    };
    let consumed = process_trigger(ctx);
    if typed && consumed == 0 {
        ctx.forward_key = true;
        1
    } else {
        consumed
    }
}

// ---------------------------------------------------------------------------
// Key entry point with the trigger decision, key query and Windows key mapping
// ---------------------------------------------------------------------------

/// `sekka_context_query_key`: the key would not be consumed; the application
/// gets it untouched
pub const SEKKA_KEY_PASS: c_int = 0;
/// `sekka_context_query_key`: the key would be consumed and not forwarded
pub const SEKKA_KEY_EAT: c_int = 1;
/// `sekka_context_query_key`: the key would be consumed, whatever it commits
/// goes out first, and then the key itself is forwarded to the application
pub const SEKKA_KEY_COMMIT_AND_FORWARD: c_int = 2;

/// The trigger key of a new context: Ctrl+j
const DEFAULT_TRIGGER_KEY: (u32, u32) = (0x6A, MOD_CTRL);

/// The most trigger keys `sekka_context_set_trigger_keys` accepts
const MAX_TRIGGER_KEYS: usize = 16;

/// The X11 keysym of Space
const SPACE_KEYSYM: u32 = 0x20;

/// The body of `sekka_context_handle_key`: fcitx5-sekka's `SekkaState::keyEvent`
/// decision order, applied to this context
///
/// 1. A lone modifier key (press or release) is not consumed and changes nothing.
/// 2. A release takes the release path of `sekka_context_process_key_event`.
/// 3. With SandS on, an unmodified Space press takes the press path of
///    `sekka_context_process_key_event` before the trigger decision.
/// 4. A key whose normalized form is one of the trigger keys runs
///    `sekka_context_trigger`.
/// 5. Anything else takes the press path of `sekka_context_process_key_event`
///    with the keysym and modifiers as given (not normalized).
fn handle_key_event(
    ctx: &mut SekkaContextFfi,
    keysym: u32,
    modifiers: u32,
    is_release: bool,
) -> c_int {
    if is_lone_modifier_key(keysym) {
        return 0;
    }
    if is_release {
        return process_key_event(ctx, keysym, modifiers, true);
    }
    if ctx.keys.options().sands_enabled && keysym == SPACE_KEYSYM && modifiers == 0 {
        return process_key_event(ctx, keysym, modifiers, false);
    }
    if ctx.trigger_keys.contains(&normalize_key(keysym, modifiers)) {
        return trigger_key_event(ctx);
    }
    process_key_event(ctx, keysym, modifiers, false)
}

/// The verdict `sekka_context_handle_key` would give for this key, worked out on
/// a copy of the context so that nothing in `ctx` changes and nothing is learned
fn query_key_event(ctx: &SekkaContextFfi, keysym: u32, modifiers: u32, is_release: bool) -> c_int {
    let mut fork = SekkaContextFfi {
        ctx: ctx.ctx.fork_without_learning(),
        forward_key: ctx.forward_key,
        keys: ctx.keys.clone(),
        hint_keysym: ctx.hint_keysym,
        trigger_keys: ctx.trigger_keys.clone(),
        release_forward_as_text: ctx.release_forward_as_text,
    };
    if handle_key_event(&mut fork, keysym, modifiers, is_release) == 0 {
        SEKKA_KEY_PASS
    } else if fork.forward_key {
        SEKKA_KEY_COMMIT_AND_FORWARD
    } else {
        SEKKA_KEY_EAT
    }
}

/// Sets the conversion trigger keys of `sekka_context_handle_key`
///
/// # Arguments
/// * `ctx` - pointer to the input context
/// * `keys` - `count` (keysym, modifiers) pairs flattened:
///   `keys[2*i]` = keysym, `keys[2*i+1]` = modifiers (Shift `0x1`, Ctrl `0x4`,
///   Alt `0x8`, Super `0x40`). May be NULL when `count` is 0.
/// * `count` - the number of pairs, 0 to 16; 0 leaves no trigger key
///
/// Keys are compared after the same normalization as fcitx-utils'
/// `Key::normalize()` on both sides, so Ctrl+j and Ctrl+J are the same key. A
/// new context has Ctrl+j (`(0x6A, 0x4)`) alone. Whether an unmodified Space is
/// one of the keys is handed to SandS (the `space_is_trigger` of
/// `sekka_context_set_key_options`, which stays as the last call of either
/// function set it); SandS and the sticky shift key themselves do not change,
/// and neither does anything typed so far. `sekka_context_trigger` and
/// `sekka_context_process_key_event` do not read these keys.
///
/// # Returns
/// 1 when the keys were applied. 0 for a NULL `ctx`, a NULL `keys` with `count`
/// above 0, a `count` above 16, or on panic; the previous keys then stay.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
/// `keys` must be NULL or point to at least `2 * count` readable `u32` values.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_set_trigger_keys(
    ctx: *mut SekkaContextFfi,
    keys: *const u32,
    count: usize,
) -> c_int {
    if ctx.is_null() || count > MAX_TRIGGER_KEYS || (keys.is_null() && count > 0) {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        let flat: &[u32] = if count == 0 {
            &[]
        } else {
            unsafe { slice::from_raw_parts(keys, count * 2) }
        };
        let trigger_keys: Vec<(u32, u32)> = flat
            .chunks_exact(2)
            .map(|pair| normalize_key(pair[0], pair[1]))
            .collect();
        let space_is_trigger = trigger_keys.contains(&normalize_key(SPACE_KEYSYM, 0));
        ctx.trigger_keys = trigger_keys;
        ctx.keys.set_space_is_trigger(space_is_trigger);
        1
    }))
    .unwrap_or(0)
}

/// Processes a key event, deciding the conversion trigger itself
///
/// The entry point for a frontend that keeps no decisions of its own. It runs
/// the order fcitx5-sekka's key handler uses, here in libsekka:
///
/// 1. A lone modifier key (Shift, Control, Meta, Alt, Super, Hyper, left or
///    right) returns 0 and changes nothing, pressed or released.
/// 2. A release is `sekka_context_process_key_event` with `is_release` set.
/// 3. With SandS on (`sekka_context_set_key_options`), an unmodified Space press
///    is `sekka_context_process_key_event`, even when Space is a trigger key:
///    released alone, the Space then converts by itself.
/// 4. A key that is one of the trigger keys (`sekka_context_set_trigger_keys`,
///    compared after normalization) is `sekka_context_trigger`.
/// 5. Any other key is `sekka_context_process_key_event` with `keysym` and
///    `modifiers` as given.
///
/// # Arguments
/// * `ctx` - pointer to the input context
/// * `keysym` - the X11 key symbol value, read as by
///   `sekka_context_process_key_event` (for Alt without Ctrl or Super, the
///   character with Shift applied; `sekka_keysym_from_windows_key` gives it)
/// * `modifiers` - Shift `0x1`, Ctrl `0x4`, Alt `0x8`, Super `0x40`
/// * `is_release` - non-zero for a key release
///
/// The committed text is taken with `sekka_context_poll_output`, the forward
/// request with `sekka_context_take_forward_key` (for a consumed release it
/// means: deliver a Space press and release), and the preedit with
/// `sekka_context_get_preedit` and `sekka_context_get_preedit_cursor_pos`.
///
/// # Returns
/// 1 when the event was consumed and 0 when it was not. 0 for a NULL pointer
/// or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_handle_key(
    ctx: *mut SekkaContextFfi,
    keysym: u32,
    modifiers: u32,
    is_release: c_int,
) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        handle_key_event(ctx, keysym, modifiers, is_release != 0)
    }))
    .unwrap_or(0)
}

/// Tells what `sekka_context_handle_key` would do with a key, without doing it
///
/// For a frontend that must answer whether it takes a key before it handles the
/// key (TSF's `OnTestKeyDown`). Nothing changes: not the context, not the
/// output queue, not the forward request, not the guide, and no dictionary
/// learns, even when the answer involves committing a staged candidate.
///
/// # Arguments
/// The same as `sekka_context_handle_key`.
///
/// # Returns
/// For `sekka_context_handle_key` called in the same state with the same key:
/// - `SEKKA_KEY_PASS` (0) when it would return 0,
/// - `SEKKA_KEY_EAT` (1) when it would return 1 with no forward request,
/// - `SEKKA_KEY_COMMIT_AND_FORWARD` (2) when it would return 1 with a forward
///   request (commit first, then let the application have the key).
///
/// `SEKKA_KEY_PASS` for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_query_key(
    ctx: *const SekkaContextFfi,
    keysym: u32,
    modifiers: u32,
    is_release: c_int,
) -> c_int {
    if ctx.is_null() {
        return SEKKA_KEY_PASS;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        query_key_event(ctx, keysym, modifiers, is_release != 0)
    }))
    .unwrap_or(SEKKA_KEY_PASS)
}

/// Reads a Windows key event as the keysym and modifiers of
/// `sekka_context_handle_key` and `sekka_context_query_key`
///
/// A pure function: it calls no OS API, and the caller collects the characters.
///
/// # Arguments
/// * `vk` - the virtual key (the `wParam` of the key event)
/// * `scan_code` - bits 16-23 of the `lParam`
/// * `extended` - bit 24 of the `lParam` (non-zero for an extended key)
/// * `ch` - the UTF-32 character `ToUnicodeEx` gives with the modifiers as they
///   are, 0 when none; for VK_PACKET, the injected character
/// * `ch_plain` - the character `ToUnicodeEx` gives with Ctrl and Alt released,
///   0 when none
/// * `modifiers` - Shift `0x1`, Ctrl `0x4`, Alt `0x8`, Super `0x40`
/// * `out_keysym`, `out_modifiers` - where the result is written
///
/// A printable character is its own keysym; BackSpace, Tab, Return, Escape,
/// the arrows, Home, End, Page Up/Down, Insert, Delete, F1-F24 and the lone
/// modifier keys (left and right) come from a fixed table, never from the
/// virtual key's number. With Ctrl or Super a letter is the uppercase letter
/// (`VK 0x41-0x5A`); with Alt but neither Ctrl nor Super the key is
/// `ch_plain` (Alt+f is `f`, Alt+Shift+f is `F`). The modifiers are written
/// back with only the four bits above.
///
/// # Returns
/// 1 after writing both outputs. 0 for a key with no keysym, a NULL output or
/// on panic; nothing is written then.
///
/// # Safety
/// `out_keysym` and `out_modifiers` must each be NULL or point to a writable
/// `u32`.
#[no_mangle]
#[allow(clippy::too_many_arguments)] // the fixed C ABI of the Interface contract
pub unsafe extern "C" fn sekka_keysym_from_windows_key(
    vk: u32,
    scan_code: u32,
    extended: c_int,
    ch: u32,
    ch_plain: u32,
    modifiers: u32,
    out_keysym: *mut u32,
    out_modifiers: *mut u32,
) -> c_int {
    if out_keysym.is_null() || out_modifiers.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(
        || match keysym_from_windows_key(vk, scan_code, extended != 0, ch, ch_plain, modifiers) {
            Some((keysym, mods)) => {
                unsafe {
                    *out_keysym = keysym;
                    *out_modifiers = mods;
                }
                1
            }
            None => 0,
        },
    ))
    .unwrap_or(0)
}

/// Reads an IBus key event as the keysym, modifiers and release flag of
/// `sekka_context_handle_key` and `sekka_context_query_key`
///
/// A pure function. The result is the key fcitx5-sekka passes to libsekka for
/// the same event, so an IBus frontend needs no key rules of its own.
///
/// # Arguments
/// * `keyval` - the keysym IBus passes (Shift and Caps Lock already applied)
/// * `keycode` - the hardware keycode; not used by the mapping
/// * `state` - the IBus modifier state, including `IBUS_RELEASE_MASK`
///   (`1 << 30`)
/// * `out_keysym`, `out_modifiers`, `out_is_release` - where the result is
///   written
///
/// The modifiers are written with only Shift `0x1`, Ctrl `0x4`, Alt `0x8` and
/// Super `0x40` (from MOD4 `1 << 6` or SUPER `1 << 26`); Caps Lock, Num Lock,
/// the buttons, HANDLED, FORWARD, RELEASE and the other bits are dropped. With
/// Ctrl or Super a lowercase letter becomes uppercase; ISO_Left_Tab becomes
/// Tab; any other keyval is written as it is. `out_is_release` is 1 when
/// `state` has `1 << 30`, otherwise 0.
///
/// # Returns
/// 1 after writing the three outputs. 0 for a NULL output, keyval 0 or on
/// panic; nothing is written then.
///
/// # Safety
/// `out_keysym` and `out_modifiers` must each be NULL or point to a writable
/// `u32`, and `out_is_release` NULL or point to a writable `int`.
#[no_mangle]
pub unsafe extern "C" fn sekka_keysym_from_ibus_key(
    keyval: u32,
    keycode: u32,
    state: u32,
    out_keysym: *mut u32,
    out_modifiers: *mut u32,
    out_is_release: *mut c_int,
) -> c_int {
    if out_keysym.is_null() || out_modifiers.is_null() || out_is_release.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(
        || match keysym_from_ibus_key(keyval, keycode, state) {
            Some((keysym, mods, is_release)) => {
                unsafe {
                    *out_keysym = keysym;
                    *out_modifiers = mods;
                    *out_is_release = c_int::from(is_release);
                }
                1
            }
            None => 0,
        },
    ))
    .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Candidate pages, labels, key settings and the preedit state
// ---------------------------------------------------------------------------

/// `sekka_context_get_preedit_state`: the preedit is empty
pub const SEKKA_PREEDIT_EMPTY: c_int = 0;
/// `sekka_context_get_preedit_state`: the preedit is being typed (romaji, kana
/// or a hint not yet converted)
pub const SEKKA_PREEDIT_INPUT: c_int = 1;
/// `sekka_context_get_preedit_state`: the preedit is a conversion result (the
/// staged first candidate, or the selected candidate while reselecting)
pub const SEKKA_PREEDIT_CONVERTED: c_int = 2;

/// The page of the open candidate window, worked out the way fcitx5-sekka's
/// candidate list did it
struct PageView {
    /// The index of the first candidate on the page
    start: usize,
    /// The number of candidates on the page
    count: usize,
    /// The number of candidates in the window
    total: usize,
    /// The page size (the number of selection keys)
    size: usize,
}

/// The page holding the selected candidate of the innermost step, or `None`
/// when its candidate window is closed (no candidates)
fn page_view(ctx: &SekkaContextFfi) -> Option<PageView> {
    let active = ctx.ctx.active();
    let total = active.get_candidates().len();
    let size = active.page_size();
    if total == 0 || size == 0 {
        return None;
    }
    let index = active.get_candidate_index();
    let start = if index >= 0 {
        (index as usize / size) * size
    } else {
        0
    };
    let count = size.min(total.saturating_sub(start));
    Some(PageView {
        start,
        count,
        total,
        size,
    })
}

/// Selects candidate `index` of the open window, as `sekka_context_select_candidate`
/// does; 1 when it was selected, 0 (nothing changes) otherwise
fn select_page_head(ctx: &mut SekkaContextFfi, index: usize) -> c_int {
    match c_int::try_from(index) {
        Ok(index) if select_candidate_at(ctx, index) => 1,
        _ => 0,
    }
}

/// Tells whether the preedit is empty, being typed, or a conversion result
///
/// For a frontend that styles the preedit by its state (the display attributes
/// of TSF).
///
/// - `SEKKA_PREEDIT_EMPTY` (0) when `sekka_context_get_preedit` is empty.
/// - `SEKKA_PREEDIT_CONVERTED` (2) when the first candidate is staged in the
///   preedit (after Ctrl-J, and again after Esc or Ctrl-G back out of
///   reselection) or while reselecting (the candidate window is open).
/// - `SEKKA_PREEDIT_INPUT` (1) otherwise: romaji being typed, including a hint
///   (`Kandou;ai`) before it is converted.
///
/// While registering a word, the preedit is the word being assembled
/// (`sekka_context_get_preedit`) and the state follows the innermost step:
/// `SEKKA_PREEDIT_CONVERTED` while that step stages a candidate or reselects,
/// otherwise `SEKKA_PREEDIT_INPUT` for a non-empty word and
/// `SEKKA_PREEDIT_EMPTY` for an empty one.
///
/// # Returns
/// One of the three values above. `SEKKA_PREEDIT_EMPTY` for a NULL pointer or
/// on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_preedit_state(ctx: *mut SekkaContextFfi) -> c_int {
    if ctx.is_null() {
        return SEKKA_PREEDIT_EMPTY;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        if preedit_text(ctx).is_empty() {
            return SEKKA_PREEDIT_EMPTY;
        }
        let active = ctx.ctx.active();
        if active.has_staged_candidate() || !active.get_candidates().is_empty() {
            SEKKA_PREEDIT_CONVERTED
        } else {
            SEKKA_PREEDIT_INPUT
        }
    }))
    .unwrap_or(SEKKA_PREEDIT_EMPTY)
}

/// Returns the index of the first candidate on the page of the candidate window
///
/// The page is the one holding the selected candidate: `(index / k) * k`, where
/// `index` is `sekka_context_get_candidate_index` and `k` the number of
/// selection keys (`sekka_context_set_selection_keys`); 0 when nothing is
/// selected. Like the other candidate functions, follows the innermost step
/// while registering a word.
///
/// # Returns
/// The index, or -1 when the candidate window is closed
/// (`sekka_context_get_candidate_count` is 0), for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_page_start(ctx: *mut SekkaContextFfi) -> c_int {
    if ctx.is_null() {
        return -1;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        page_view(ctx).map_or(-1, |page| page.start as c_int)
    }))
    .unwrap_or(-1)
}

/// Returns the number of candidates on the page of the candidate window
///
/// `min(k, n - page_start)`, where `k` is the number of selection keys, `n`
/// `sekka_context_get_candidate_count` and `page_start`
/// `sekka_context_get_page_start`: `k` except on a last page that is not full.
///
/// # Returns
/// The number, or 0 when the candidate window is closed, for a NULL pointer or
/// on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_page_candidate_count(
    ctx: *mut SekkaContextFfi,
) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        page_view(ctx).map_or(0, |page| page.count as c_int)
    }))
    .unwrap_or(0)
}

/// Returns the number of pages of the candidate window
///
/// `(n + k - 1) / k`, where `n` is `sekka_context_get_candidate_count` and `k`
/// the number of selection keys.
///
/// # Returns
/// The number, or 0 when the candidate window is closed, for a NULL pointer or
/// on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_page_count(ctx: *mut SekkaContextFfi) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        page_view(ctx).map_or(0, |page| {
            ((page.total + page.size - 1) / page.size) as c_int
        })
    }))
    .unwrap_or(0)
}

/// Returns the page of the candidate window being shown, counted from 0
///
/// `page_start / k`, where `page_start` is `sekka_context_get_page_start` and
/// `k` the number of selection keys.
///
/// # Returns
/// The page, or -1 when the candidate window is closed, for a NULL pointer or
/// on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_current_page(ctx: *mut SekkaContextFfi) -> c_int {
    if ctx.is_null() {
        return -1;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        page_view(ctx).map_or(-1, |page| (page.start / page.size) as c_int)
    }))
    .unwrap_or(-1)
}

/// Returns the label of a position on the page of the candidate window
///
/// The selection key at `position` followed by `". "` (fcitx5's
/// `CommonCandidateList::setSelectionKey` form): with the default keys
/// `asdfjkl`, position 0 is `"a. "` and position 6 is `"l. "`. Pressing that
/// key commits the candidate at that position.
///
/// The caller is responsible for freeing the returned pointer with
/// `sekka_free_string`.
///
/// # Returns
/// The label for `0 <= position < sekka_context_get_page_candidate_count`.
/// NULL for any other position, when the candidate window is closed, for a
/// NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_get_page_label(
    ctx: *mut SekkaContextFfi,
    position: c_int,
) -> *mut c_char {
    if ctx.is_null() || position < 0 {
        return ptr::null_mut();
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*ctx };
        let position = position as usize;
        match page_view(ctx) {
            Some(page) if position < page.count => {
                let key = ctx.ctx.active().selection_keys()[position];
                match CString::new(format!("{}. ", key)) {
                    Ok(cstr) => cstr.into_raw(),
                    Err(_) => ptr::null_mut(),
                }
            }
            _ => ptr::null_mut(),
        }
    }))
    .unwrap_or(ptr::null_mut())
}

/// Moves the candidate window to the next page (a page button or the wheel of
/// the candidate window)
///
/// Selects the first candidate of the next page, the same way as
/// `sekka_context_select_candidate`. Nothing is committed.
///
/// # Returns
/// 1 when the page moved. 0, changing nothing, on the last page, when the
/// candidate window is closed, for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_next_page(ctx: *mut SekkaContextFfi) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        match page_view(ctx) {
            Some(page) if page.start + page.size < page.total => {
                select_page_head(ctx, page.start + page.size)
            }
            _ => 0,
        }
    }))
    .unwrap_or(0)
}

/// Moves the candidate window to the previous page
///
/// Selects the first candidate of the previous page, the same way as
/// `sekka_context_select_candidate`. Nothing is committed.
///
/// # Returns
/// 1 when the page moved. 0, changing nothing, on the first page, when the
/// candidate window is closed, for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_prev_page(ctx: *mut SekkaContextFfi) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        match page_view(ctx) {
            Some(page) if page.start > 0 => select_page_head(ctx, page.start - page.size),
            _ => 0,
        }
    }))
    .unwrap_or(0)
}

/// Moves the candidate window to a page, counted from 0
///
/// Selects candidate `page * k` (`k` the number of selection keys), the same
/// way as `sekka_context_select_candidate`. Nothing is committed.
///
/// # Returns
/// 1 when `0 <= page * k < n` (`n` is `sekka_context_get_candidate_count`) and
/// the page was selected. 0, changing nothing, for any other page, when the
/// candidate window is closed, for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_select_page(
    ctx: *mut SekkaContextFfi,
    page: c_int,
) -> c_int {
    if ctx.is_null() || page < 0 {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        let Some(view) = page_view(ctx) else {
            return 0;
        };
        match (page as usize).checked_mul(view.size) {
            Some(start) if start < view.total => select_page_head(ctx, start),
            _ => 0,
        }
    }))
    .unwrap_or(0)
}

/// Turns SandS on or off, leaving every other key setting as it is
///
/// Only SandS changes: the sticky shift key, the hint key and whether an
/// unmodified Space is a trigger key (as `sekka_context_set_trigger_keys` or
/// `sekka_context_set_key_options` last set it) stay, so the order of the calls
/// does not matter. A held Space and a pending sticky key are dropped, as by
/// `sekka_context_set_key_options`. A new context starts with SandS off.
///
/// # Arguments
/// * `ctx` - pointer to the input context
/// * `enabled` - non-zero turns SandS on
///
/// # Returns
/// 1 when applied. 0 for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_set_sands(
    ctx: *mut SekkaContextFfi,
    enabled: c_int,
) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        ctx.keys.set_sands(enabled != 0);
        1
    }))
    .unwrap_or(0)
}

/// Sets the sticky shift key from a key and its modifiers, leaving SandS and
/// the trigger keys as they are
///
/// # Arguments
/// * `ctx` - pointer to the input context
/// * `keysym` - 0 disables sticky shift; otherwise the keysym of the key,
///   accepted as by the `sticky_keysym` of `sekka_context_set_key_options`
/// * `modifiers` - the modifiers of the configured key (Shift `0x1`, Ctrl
///   `0x4`, Alt `0x8`, Super `0x40`); a key with any modifier is not a single
///   printable symbol and is not accepted
///
/// SandS and whether Space is a trigger key do not change. A held Space and a
/// pending sticky key are dropped. A hint key equal to the sticky shift key is
/// not in effect (sticky shift keeps the key), as with
/// `sekka_context_set_key_options`.
///
/// # Returns
/// 1 when the key was applied (0 included). 0 when `modifiers` is not 0 or the
/// keysym is not accepted: sticky shift is then disabled. 0 for a NULL pointer
/// or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_set_sticky_key(
    ctx: *mut SekkaContextFfi,
    keysym: u32,
    modifiers: u32,
) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        let applied = if modifiers != 0 {
            ctx.keys.set_sticky_keysym(0);
            false
        } else {
            ctx.keys.set_sticky_keysym(keysym)
        };
        ctx.apply_hint_key();
        if applied {
            1
        } else {
            0
        }
    }))
    .unwrap_or(0)
}

/// Sets the hint key from a key and its modifiers
///
/// The same as `sekka_context_set_hint_key(ctx, keysym)` when `modifiers` is
/// 0. A key with any modifier (Shift `0x1`, Ctrl `0x4`, Alt `0x8`, Super
/// `0x40`) is not a single printable symbol: it is not accepted and hints are
/// turned off.
///
/// # Returns
/// What `sekka_context_set_hint_key` returns when `modifiers` is 0; otherwise
/// 0. 0 for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_set_hint_key_with_modifiers(
    ctx: *mut SekkaContextFfi,
    keysym: u32,
    modifiers: u32,
) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        if modifiers != 0 {
            set_hint_keysym(ctx, 0);
            0
        } else {
            set_hint_keysym(ctx, keysym)
        }
    }))
    .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Key strings and release forwards (M026)
// ---------------------------------------------------------------------------

/// Reads a key written the way fcitx5 writes it ("Control+j", "semicolon",
/// "Shift+space") as a keysym and modifiers
///
/// The modifiers `Control`, `Alt`, `Shift` and `Super`, each followed by `+`,
/// come before one key name. A key name is a case-sensitive xkb name (`a`,
/// `J`, `semicolon`, `space`, `Return`, `BackSpace`, `F1`, `Prior`, ...), one
/// printable character (`;` is the same as `semicolon`) or `U` and a code
/// point in hex (`U3042`). Every keysym `sekka_keysym_from_windows_key` can
/// return has a name. The result is as written, not normalized: `Control+J`
/// is (`J`, Ctrl) and `Control+j` is (`j`, Ctrl), which the trigger keys
/// compare as the same key.
///
/// # Arguments
/// * `text` - the key string, NUL-terminated UTF-8
/// * `out_keysym` - where the keysym is written
/// * `out_modifiers` - where the modifiers are written: Shift `0x1`, Ctrl
///   `0x4`, Alt `0x8`, Super `0x40`
///
/// # Returns
/// 1 after writing both outputs; the empty string is "no key" and writes
/// (0, 0). 0 for a string that cannot be read (`return`, `control+j`,
/// `Ctrl+j`, `Control+`, an unknown name), a NULL `text` or output, a `text`
/// that is not UTF-8, or on panic; nothing is written then.
///
/// # Safety
/// `text` must be NULL or point to a NUL-terminated string. `out_keysym` and
/// `out_modifiers` must each be NULL or point to a writable `u32`.
#[no_mangle]
pub unsafe extern "C" fn sekka_key_from_string(
    text: *const c_char,
    out_keysym: *mut u32,
    out_modifiers: *mut u32,
) -> c_int {
    if text.is_null() || out_keysym.is_null() || out_modifiers.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Ok(text) = unsafe { CStr::from_ptr(text) }.to_str() else {
            return 0;
        };
        match key_from_string(text) {
            Some((keysym, modifiers)) => {
                unsafe {
                    *out_keysym = keysym;
                    *out_modifiers = modifiers;
                }
                1
            }
            None => 0,
        }
    }))
    .unwrap_or(0)
}

/// Turns a forward that a key release asks for into a commit of that key's
/// character (off for a new context)
///
/// For a frontend that cannot send a key press to the application after the
/// fact (TSF). When on and the handling of a key release asks for the key to be
/// forwarded (today only a SandS Space pressed and released alone), the key's
/// character (`" "` for Space) is added to the end of the committed output
/// (`sekka_context_poll_output`) instead, and `sekka_context_take_forward_key`
/// returns 0. Whether the release is consumed does not change. A forward asked
/// for by a key press (Tab, Enter, a key after a sticky shift key, ...) is
/// unchanged. `sekka_context_query_key` answers with the same setting (a SandS
/// Space tap's release is `SEKKA_KEY_EAT` when on). A held Space, a pending
/// sticky key and the preedit do not change. fcitx5-sekka does not call this.
///
/// # Arguments
/// * `ctx` - pointer to the input context
/// * `enabled` - non-zero turns it on
///
/// # Returns
/// 1 when applied. 0 for a NULL pointer or on panic.
///
/// # Safety
/// `ctx` must be NULL or an unfreed pointer returned by `sekka_context_new`.
#[no_mangle]
pub unsafe extern "C" fn sekka_context_set_release_forward_as_text(
    ctx: *mut SekkaContextFfi,
    enabled: c_int,
) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &mut *ctx };
        ctx.release_forward_as_text = enabled != 0;
        1
    }))
    .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dictionary::dict_format;
    use crate::dictionary::DictEntry;
    use crate::key_options::KeyOptions;
    use std::collections::BTreeMap;
    use std::ffi::CStr;

    #[test]
    fn creating_and_freeing_a_context() {
        unsafe {
            let ctx = sekka_context_new();
            assert!(!ctx.is_null());
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn freeing_a_null_pointer_is_safe() {
        unsafe {
            sekka_context_free(ptr::null_mut());
            sekka_free_string(ptr::null_mut());
            sekka_free_dictionary(ptr::null_mut());
        }
    }

    #[test]
    fn operations_on_a_null_context_are_safe() {
        unsafe {
            sekka_context_reset(ptr::null_mut());
            assert_eq!(sekka_context_process_key_event(ptr::null_mut(), 0, 0, 0), 0);
            assert!(sekka_context_get_preedit(ptr::null_mut()).is_null());
            assert_eq!(sekka_context_get_preedit_cursor_pos(ptr::null_mut()), 0);
            assert!(sekka_context_poll_output(ptr::null_mut()).is_null());
            assert_eq!(sekka_context_get_candidate_index(ptr::null_mut()), -1);
            assert_eq!(sekka_context_take_forward_key(ptr::null_mut()), 0);
        }
    }

    #[test]
    fn the_version_string_can_be_obtained() {
        unsafe {
            let ver = sekka_get_version();
            assert!(!ver.is_null());
            let ver_str = CStr::from_ptr(ver);
            let ver_str = ver_str
                .to_str()
                .expect("failed to convert the version string to UTF-8");
            assert!(!ver_str.is_empty());
            // Confirm it matches the version in Cargo.toml.
            assert_eq!(ver_str, env!("CARGO_PKG_VERSION"));
        }
    }

    #[test]
    fn key_input_updates_the_preedit() {
        unsafe {
            let ctx = sekka_context_new();
            assert!(!ctx.is_null());

            // Type 'a' -> the romaji "a" appears in the preedit.
            let consumed = sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            assert_eq!(consumed, 1);

            let preedit = sekka_context_get_preedit(ctx);
            assert!(!preedit.is_null());
            let preedit_str = CStr::from_ptr(preedit);
            assert_eq!(preedit_str.to_str().unwrap(), "a");
            sekka_free_string(preedit);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn release_events_are_ignored() {
        unsafe {
            let ctx = sekka_context_new();
            let consumed = sekka_context_process_key_event(ctx, b'a' as u32, 0, 1);
            assert_eq!(consumed, 0);
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn enter_during_input_commits_the_romaji_as_is_and_forwards() {
        unsafe {
            let ctx = sekka_context_new();

            // Type "ls" (the romaji accumulates in the buffer).
            sekka_context_process_key_event(ctx, b'l' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b's' as u32, 0, 0);

            // Enter commits the romaji as it is and the key is forwarded too (D-03).
            let consumed = sekka_context_process_key_event(ctx, 0xFF0D, 0, 0);
            assert_eq!(consumed, 1);

            // The preedit becomes empty.
            let preedit = sekka_context_get_preedit(ctx);
            let preedit_str = CStr::from_ptr(preedit);
            assert_eq!(preedit_str.to_str().unwrap(), "");
            sekka_free_string(preedit);

            // Poll the output (the romaji as it is, "ls").
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            let output_str = CStr::from_ptr(output);
            assert_eq!(output_str.to_str().unwrap(), "ls");
            sekka_free_string(output);

            // Confirm the queue is now empty.
            let output2 = sekka_context_poll_output(ctx);
            assert!(output2.is_null());

            // The same key (Enter) is forwarded.
            assert_eq!(sekka_context_take_forward_key(ctx), 1);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_printable_symbol_during_input_is_appended_to_the_romaji_and_not_forwarded() {
        // D-158 / COMMIT-01 tracer (todo symptom 2's keystroke sequence `C t r l +`).
        // Before D-158, `+` (0x2B) is not `is_romaji_char`, so it fell into the
        // "Anything else" branch: the romaji buffer ("Ctrl") was committed as-is and
        // `+` was forwarded, losing the `+` whenever the client fails to reflect the
        // commit before processing the forwarded key. D-158 appends the printable key
        // to whatever this key event commits, so it goes out as a single "Ctrl+" and
        // nothing is forwarded.
        unsafe {
            let ctx = sekka_context_new();

            sekka_context_process_key_event(ctx, b'C' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b't' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'r' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'l' as u32, 0, 0);

            let consumed = sekka_context_process_key_event(ctx, 0x2B, 0, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "Ctrl+");
            sekka_free_string(output);

            let output2 = sekka_context_poll_output(ctx);
            assert!(output2.is_null());

            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            let preedit = sekka_context_get_preedit(ctx);
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "");
            sekka_free_string(preedit);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_space_during_input_is_appended_to_the_romaji_and_not_forwarded() {
        // D-158 (Phase 9): Space is a printable key (`is_printable_ascii`), so it is
        // no longer a non-character key that commits-and-forwards (D-03/D-166: this
        // test used to be `non_character_keys_during_input_commit_the_romaji_and_forward`).
        // It is appended to the romaji buffer's commit instead, and not forwarded.
        unsafe {
            let ctx = sekka_context_new();

            sekka_context_process_key_event(ctx, b'h' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);

            let consumed = sekka_context_process_key_event(ctx, 0x20, 0, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "hi ");
            sekka_free_string(output);

            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn escape_during_input_commits_the_romaji_as_is_and_forwards() {
        unsafe {
            let ctx = sekka_context_new();

            for ch in "abc".bytes() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }

            let consumed = sekka_context_process_key_event(ctx, 0xFF1B, 0, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "abc");
            sekka_free_string(output);

            assert_eq!(sekka_context_take_forward_key(ctx), 1);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn the_case_is_preserved_on_commit() {
        // D-158 (Phase 9): Space is now appended to the commit ("Hello ") instead of
        // being a separate forwarded key; the case-preservation claim this test
        // fixes is unchanged.
        unsafe {
            let ctx = sekka_context_new();

            for ch in "Hello".bytes() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }

            let consumed = sekka_context_process_key_event(ctx, 0x20, 0, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "Hello ");
            sekka_free_string(output);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn symbols_during_input_accumulate_in_the_romaji_buffer() {
        // D-20/D-29: `.` joined the accepted symbol set, so it is treated as a
        // character key (accumulating in the buffer) rather than a non-character key
        // (which would immediately commit the romaji buffer and forward to the
        // application). The expectations are the exact opposite of the pre-flip test.
        unsafe {
            let ctx = sekka_context_new();

            sekka_context_process_key_event(ctx, b'k' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            let consumed = sekka_context_process_key_event(ctx, b'.' as u32, 0, 0);
            assert_eq!(consumed, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null(), "a symbol key should not commit");
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            let preedit = sekka_context_get_preedit(ctx);
            assert!(!preedit.is_null());
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "ka.");
            sekka_free_string(preedit);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn digits_during_input_accumulate_in_the_romaji_buffer() {
        // D-21/D-29: digits (0-9) became character keys, accepted together with
        // upstream's number conversion branch (NumberOnly/NumberPrefixed). The
        // expectations are the exact opposite of the pre-flip test.
        unsafe {
            let ctx = sekka_context_new();

            sekka_context_process_key_event(ctx, b'k' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            let consumed = sekka_context_process_key_event(ctx, b'1' as u32, 0, 0);
            assert_eq!(consumed, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null(), "a digit key should not commit");
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            let preedit = sekka_context_get_preedit(ctx);
            assert!(!preedit.is_null());
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "ka1");
            sekka_free_string(preedit);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn is_romaji_char_accepts_digits_0_to_9() {
        // D-21: pins that 0x30('0') to 0x39('9') are true for is_romaji_char on its own.
        for keysym in 0x30u32..=0x39 {
            assert!(is_romaji_char(keysym), "keysym={:#x}", keysym);
        }
    }

    #[test]
    fn is_romaji_char_accepts_a_hyphen_as_a_character_key() {
        // 02-01: pins with is_romaji_char alone that `-` (keysym 0x2D) is a character
        // key. The character key set of spec.md FR-003/FR-014 and REQUIREMENTS.md
        // FR-003 lists `-` explicitly, and the implementation (the trailing
        // `|| keysym == b'-' as u32`) was confirmed to match (02-RESEARCH.md Open
        // Question 1 / Assumptions Log A4).
        assert!(is_romaji_char(b'-' as u32));
    }

    #[test]
    fn is_printable_ascii_covers_exactly_0x20_to_0x7e() {
        // D-158: pins the boundary of `is_printable_ascii` on its own, including
        // that control keysyms outside the printable ASCII range (BackSpace,
        // Enter, Tab, Escape, the arrow keys) are never treated as printable
        // (09-RESEARCH Security Domain: do not append control keys as printable
        // characters).
        for keysym in [0x1Fu32, 0x7Fu32] {
            assert!(!is_printable_ascii(keysym), "keysym={:#x}", keysym);
        }
        for keysym in [0x20u32, 0x2Bu32, 0x7Eu32] {
            assert!(is_printable_ascii(keysym), "keysym={:#x}", keysym);
        }
        for keysym in [
            0xFF08u32, 0xFF09, 0xFF0D, 0xFF1B, 0xFF51, 0xFF52, 0xFF53, 0xFF54,
        ] {
            assert!(!is_printable_ascii(keysym), "keysym={:#x}", keysym);
        }
    }

    #[test]
    fn printable_ascii_boundaries_decide_between_appending_and_forwarding() {
        // D-158: end-to-end through dispatch_input, the same boundary values as
        // `is_printable_ascii_covers_exactly_0x20_to_0x7e` decide between
        // appending (0x20, 0x7E) and the D-03 commit-and-forward path (0x1F,
        // 0x7F). Each case uses a fresh context with "k" already in the buffer.
        unsafe {
            for (keysym, expected_output, expected_forward) in [
                (0x1Fu32, "k", 1),
                (0x20, "k ", 0),
                (0x7E, "k~", 0),
                (0x7F, "k", 1),
            ] {
                let ctx = sekka_context_new();
                sekka_context_process_key_event(ctx, b'k' as u32, 0, 0);

                let consumed = sekka_context_process_key_event(ctx, keysym, 0, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);

                let output = sekka_context_poll_output(ctx);
                assert!(!output.is_null(), "keysym={:#x}", keysym);
                assert_eq!(
                    CStr::from_ptr(output).to_str().unwrap(),
                    expected_output,
                    "keysym={:#x}",
                    keysym
                );
                sekka_free_string(output);

                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    expected_forward,
                    "keysym={:#x}",
                    keysym
                );

                sekka_context_free(ctx);
            }
        }
    }

    #[test]
    fn a_printable_symbol_with_ctrl_or_super_commits_and_forwards_even_with_alt() {
        // D-162/D-188: printable keys held with Ctrl or Super (Alt or not) are
        // excluded from D-158 and from D-185's Alt passthrough (`alt_only` is false
        // as soon as Ctrl or Super is held) and keep the D-03 commit-and-forward
        // behavior, like any other modified key. Until Phase 11 a lone Alt was in this
        // list too (see the test below). Each case uses a fresh context with "k"
        // already in the buffer.
        unsafe {
            for modifiers in [MOD_CTRL, MOD_SUPER, MOD_CTRL | MOD_ALT, MOD_SUPER | MOD_ALT] {
                let ctx = sekka_context_new();
                sekka_context_process_key_event(ctx, b'k' as u32, 0, 0);

                let consumed = sekka_context_process_key_event(ctx, 0x2B, modifiers, 0);
                assert_eq!(consumed, 1, "modifiers={:#x}", modifiers);

                let output = sekka_context_poll_output(ctx);
                assert!(!output.is_null(), "modifiers={:#x}", modifiers);
                assert_eq!(
                    CStr::from_ptr(output).to_str().unwrap(),
                    "k",
                    "modifiers={:#x}",
                    modifiers
                );
                sekka_free_string(output);

                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    1,
                    "modifiers={:#x}",
                    modifiers
                );

                sekka_context_free(ctx);
            }
        }
    }

    #[test]
    fn a_printable_symbol_with_alt_alone_is_appended_without_alt_and_not_forwarded() {
        // D-185: a printable key held with Alt alone is appended to whatever this key
        // event commits and is not forwarded (the Alt is stripped by committing it as
        // text). Phase 11 and earlier committed "k" and forwarded the key (D-162).
        unsafe {
            let ctx = sekka_context_new();
            sekka_context_process_key_event(ctx, b'k' as u32, 0, 0);

            let consumed = sekka_context_process_key_event(ctx, 0x2B, MOD_ALT, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "k+");
            sekka_free_string(output);

            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn an_alt_printable_key_with_nothing_to_commit_is_consumed_and_committed_alone() {
        // D-185 (table row 1): unlike D-158 (a plain printable key with nothing to
        // commit stays unconsumed), an Alt-held printable key is consumed even then:
        // leaving it unconsumed would hand the application the Alt-modified key.
        unsafe {
            let ctx = sekka_context_new();

            let consumed = sekka_context_process_key_event(ctx, b'd' as u32, MOD_ALT, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "d");
            sekka_free_string(output);

            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(preedit_string(ctx), "");

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn alt_shift_keys_arrive_with_shift_applied_and_are_committed_as_is() {
        // D-186 (S1): fcitx5 delivers Alt+Shift+d as keysym 'D' and Alt+Shift+; as
        // keysym ':' (Shift is already applied to the keysym, and Sekka does not pass
        // Shift to libsekka), so the Alt branch commits exactly that character. Digits
        // and ':' are romaji characters, but with Alt held they never reach the romaji
        // buffer: they are committed as text.
        unsafe {
            for (keysym, expected) in [(b'D' as u32, "D"), (b':' as u32, ":"), (b'3' as u32, "3")] {
                let ctx = sekka_context_new();

                let consumed = sekka_context_process_key_event(ctx, keysym, MOD_ALT, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);

                let output = sekka_context_poll_output(ctx);
                assert!(!output.is_null(), "keysym={:#x}", keysym);
                assert_eq!(
                    CStr::from_ptr(output).to_str().unwrap(),
                    expected,
                    "keysym={:#x}",
                    keysym
                );
                sekka_free_string(output);

                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    0,
                    "keysym={:#x}",
                    keysym
                );
                assert_eq!(preedit_string(ctx), "", "keysym={:#x}", keysym);

                sekka_context_free(ctx);
            }

            // During romaji input the character is joined to the buffer in one commit.
            let ctx = sekka_context_new();
            sekka_context_process_key_event(ctx, b'k' as u32, 0, 0);

            let consumed = sekka_context_process_key_event(ctx, b':' as u32, MOD_ALT, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "k:");
            sekka_free_string(output);
            assert!(
                sekka_context_poll_output(ctx).is_null(),
                "a single commit only"
            );
            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn alt_printable_ascii_boundaries_decide_between_committing_and_forwarding() {
        // D-186 (Claude's Discretion): the printable range with Alt held is the same as
        // D-158's (0x20..=0x7E; Latin-1 such as 0xA5 is not included). Inside the range
        // the character is committed without Alt and not forwarded; outside it the key
        // is a non-character key (D-187): commit and forward when there is something to
        // commit, unconsumed when there is not. Each case uses a fresh context.
        unsafe {
            // With "k" in the buffer.
            for (keysym, expected_output, expected_forward) in [
                (0x1Fu32, "k", 1),
                (0x20, "k ", 0),
                (0x7E, "k~", 0),
                (0x7F, "k", 1),
                (0xA5, "k", 1),
            ] {
                let ctx = sekka_context_new();
                sekka_context_process_key_event(ctx, b'k' as u32, 0, 0);

                let consumed = sekka_context_process_key_event(ctx, keysym, MOD_ALT, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);

                let output = sekka_context_poll_output(ctx);
                assert!(!output.is_null(), "keysym={:#x}", keysym);
                assert_eq!(
                    CStr::from_ptr(output).to_str().unwrap(),
                    expected_output,
                    "keysym={:#x}",
                    keysym
                );
                sekka_free_string(output);

                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    expected_forward,
                    "keysym={:#x}",
                    keysym
                );

                sekka_context_free(ctx);
            }

            // With nothing in the buffer: the range is consumed and committed alone,
            // everything else stays unconsumed.
            for (keysym, expected_output) in [
                (0x20u32, Some(" ")),
                (0x7E, Some("~")),
                (0x1F, None),
                (0x7F, None),
                (0xA5, None),
            ] {
                let ctx = sekka_context_new();

                let consumed = sekka_context_process_key_event(ctx, keysym, MOD_ALT, 0);
                assert_eq!(
                    consumed,
                    if expected_output.is_some() { 1 } else { 0 },
                    "keysym={:#x}",
                    keysym
                );

                let output = sekka_context_poll_output(ctx);
                match expected_output {
                    Some(expected) => {
                        assert!(!output.is_null(), "keysym={:#x}", keysym);
                        assert_eq!(
                            CStr::from_ptr(output).to_str().unwrap(),
                            expected,
                            "keysym={:#x}",
                            keysym
                        );
                        sekka_free_string(output);
                    }
                    None => assert!(output.is_null(), "keysym={:#x}", keysym),
                }
                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    0,
                    "keysym={:#x}",
                    keysym
                );

                sekka_context_free(ctx);
            }
        }
    }

    #[test]
    fn alt_with_a_non_printable_key_commits_and_forwards_as_before() {
        // D-187 (N1): Alt with a key that is not a printable character (Enter, Esc,
        // BackSpace, Tab, Right, F1) is still a non-character key (D-162, unchanged):
        // the romaji is committed and the key is forwarded with Alt kept. Alt+BackSpace
        // does not delete a romaji character first: the BackSpace branch requires no
        // other modifier, so it falls through to commit-and-forward.
        unsafe {
            for keysym in [0xFF0Du32, 0xFF1B, 0xFF08, 0xFF09, 0xFF53, 0xFFBE] {
                let ctx = sekka_context_new();
                for ch in "Kanj".bytes() {
                    sekka_context_process_key_event(ctx, ch as u32, 0, 0);
                }

                let consumed = sekka_context_process_key_event(ctx, keysym, MOD_ALT, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);

                let output = sekka_context_poll_output(ctx);
                assert!(!output.is_null(), "keysym={:#x}", keysym);
                assert_eq!(
                    CStr::from_ptr(output).to_str().unwrap(),
                    "Kanj",
                    "keysym={:#x}",
                    keysym
                );
                sekka_free_string(output);

                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    1,
                    "keysym={:#x}",
                    keysym
                );

                sekka_context_free(ctx);
            }
        }
    }

    #[test]
    fn alt_with_a_non_printable_key_and_nothing_to_commit_is_not_consumed() {
        // D-187 (N1, unchanged D-162): with nothing to commit, Alt with a non-printable
        // key is left to the application: unconsumed, no commit, no forward request.
        unsafe {
            for keysym in [0xFF0Du32, 0xFF1B, 0xFF08, 0xFF09, 0xFF53, 0xFFBE] {
                let ctx = sekka_context_new();

                let consumed = sekka_context_process_key_event(ctx, keysym, MOD_ALT, 0);
                assert_eq!(consumed, 0, "keysym={:#x}", keysym);

                assert!(
                    sekka_context_poll_output(ctx).is_null(),
                    "keysym={:#x}",
                    keysym
                );
                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    0,
                    "keysym={:#x}",
                    keysym
                );

                sekka_context_free(ctx);
            }
        }
    }

    #[test]
    fn ctrl_or_super_with_alt_and_nothing_to_commit_is_not_consumed() {
        // D-188: Alt never gets stripped from a Ctrl+Alt / Super+Alt shortcut. With
        // nothing to commit the key is unconsumed (D-162, unchanged), for both the
        // lowercase and the uppercase keysym.
        unsafe {
            for modifiers in [
                MOD_CTRL | MOD_ALT,
                MOD_SUPER | MOD_ALT,
                MOD_CTRL | MOD_SUPER | MOD_ALT,
            ] {
                for keysym in [b'd' as u32, b'D' as u32] {
                    let ctx = sekka_context_new();

                    let consumed = sekka_context_process_key_event(ctx, keysym, modifiers, 0);
                    assert_eq!(
                        consumed, 0,
                        "keysym={:#x} modifiers={:#x}",
                        keysym, modifiers
                    );

                    assert!(
                        sekka_context_poll_output(ctx).is_null(),
                        "keysym={:#x} modifiers={:#x}",
                        keysym,
                        modifiers
                    );
                    assert_eq!(
                        sekka_context_take_forward_key(ctx),
                        0,
                        "keysym={:#x} modifiers={:#x}",
                        keysym,
                        modifiers
                    );

                    sekka_context_free(ctx);
                }
            }
        }
    }

    #[test]
    fn ctrl_or_super_with_alt_commits_and_forwards_in_the_commit_display_state_and_selection_mode()
    {
        // D-188 / D-187 (D-162, unchanged): in the commit display state and in the
        // candidate window, Ctrl+Alt / Super+Alt keys confirm what is shown and are
        // forwarded with their modifiers; Alt+Enter is not D-09's confirm key either,
        // so it confirms the selected candidate and is forwarded.
        unsafe {
            // (a) Commit display state: Ctrl+Alt+D commits 「か」 and forwards.
            let ctx = make_commit_display_state();
            let consumed = sekka_context_process_key_event(ctx, b'D' as u32, MOD_CTRL | MOD_ALT, 0);
            assert_eq!(consumed, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "か");
            sekka_free_string(output);
            assert_eq!(sekka_context_take_forward_key(ctx), 1);
            sekka_context_free(ctx);

            // (b) Candidate window: Super+Alt+d confirms the selected カ and forwards.
            let ctx = sekka_context_new();
            reselection_is_entered_for_ka_without_a_dictionary(ctx);
            sekka_context_select_candidate(ctx, 1);
            let consumed =
                sekka_context_process_key_event(ctx, b'd' as u32, MOD_SUPER | MOD_ALT, 0);
            assert_eq!(consumed, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "カ");
            sekka_free_string(output);
            assert_eq!(sekka_context_take_forward_key(ctx), 1);
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);
            sekka_context_free(ctx);

            // (c) Candidate window: Alt+Enter confirms the selected カ and forwards.
            let ctx = sekka_context_new();
            reselection_is_entered_for_ka_without_a_dictionary(ctx);
            sekka_context_select_candidate(ctx, 1);
            let consumed = sekka_context_process_key_event(ctx, 0xFF0D, MOD_ALT, 0);
            assert_eq!(consumed, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "カ");
            sekka_free_string(output);
            assert_eq!(sekka_context_take_forward_key(ctx), 1);
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn the_long_vowel_mark_accumulates_as_romaji() {
        unsafe {
            let ctx = sekka_context_new();

            sekka_context_process_key_event(ctx, b'k' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'o' as u32, 0, 0);
            let consumed = sekka_context_process_key_event(ctx, b'-' as u32, 0, 0);
            assert_eq!(consumed, 1);

            let preedit = sekka_context_get_preedit(ctx);
            assert!(!preedit.is_null());
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "ko-");
            sekka_free_string(preedit);

            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_non_character_key_with_an_empty_buffer_is_not_consumed() {
        unsafe {
            let ctx = sekka_context_new();

            let consumed = sekka_context_process_key_event(ctx, 0x20, 0, 0);
            assert_eq!(consumed, 0);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_printable_symbol_with_nothing_to_commit_is_not_consumed() {
        // D-158: a printable symbol other than Space (which the test above already
        // pins) is also unconsumed when there is nothing for this key event to
        // commit (empty buffer, no staged candidate, no flush).
        unsafe {
            let ctx = sekka_context_new();

            let consumed = sekka_context_process_key_event(ctx, 0x2B, 0, 0);
            assert_eq!(consumed, 0);

            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());

            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_lone_modifier_key_does_not_commit_romaji() {
        unsafe {
            let ctx = sekka_context_new();
            sekka_context_process_key_event(ctx, b'k' as u32, 0, 0);

            for keysym in [0xFFE1u32, 0xFFE3, 0xFFE9, 0xFFEB, 0xFE03] {
                let consumed = sekka_context_process_key_event(ctx, keysym, 0, 0);
                assert_eq!(consumed, 0);
                let preedit = sekka_context_get_preedit(ctx);
                assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "k");
                sekka_free_string(preedit);
            }

            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_lone_modifier_key_does_not_invalidate_the_commit_display_state() {
        unsafe {
            let ctx = sekka_context_new();
            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            sekka_context_trigger(ctx);
            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());

            let consumed = sekka_context_process_key_event(ctx, 0xFFE3, 0, 0);
            assert_eq!(consumed, 0);

            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);
            // Entering reselection causes neither a commit nor a delete request (stage 1 of D-18).
            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn other_keys_in_the_commit_display_state_commit_and_forward() {
        unsafe {
            let ctx = sekka_context_new();
            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            sekka_context_trigger(ctx);
            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());

            // In the commit display state every key other than Ctrl-J commits and forwards (D-12).
            let consumed = sekka_context_process_key_event(ctx, 0xFF53, 0, 0);
            assert_eq!(consumed, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "か");
            sekka_free_string(output);
            assert_eq!(sekka_context_take_forward_key(ctx), 1);

            // It is already committed, so the following Ctrl-J has nothing to reselect and is unconsumed.
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 0);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn backspace_deletes_one_romaji_character() {
        unsafe {
            let ctx = sekka_context_new();
            for ch in "kan".bytes() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }

            let consumed = sekka_context_process_key_event(ctx, 0xFF08, 0, 0);
            assert_eq!(consumed, 1);
            let preedit = sekka_context_get_preedit(ctx);
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "ka");
            sekka_free_string(preedit);

            sekka_context_process_key_event(ctx, 0xFF08, 0, 0);
            sekka_context_process_key_event(ctx, 0xFF08, 0, 0);
            let preedit = sekka_context_get_preedit(ctx);
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "");
            sekka_free_string(preedit);

            let consumed = sekka_context_process_key_event(ctx, 0xFF08, 0, 0);
            assert_eq!(consumed, 0);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn super_keys_are_non_character_keys() {
        // D-188: a key held with Super stays a non-character key (commit the romaji
        // and forward). The Alt half of this test moved to
        // `an_alt_letter_during_input_is_appended_without_alt_and_not_forwarded`
        // (D-185); Phase 11 and earlier committed and forwarded Alt keys too (D-162).
        unsafe {
            let ctx = sekka_context_new();

            sekka_context_process_key_event(ctx, b'k' as u32, 0, 0);
            let consumed = sekka_context_process_key_event(ctx, b'f' as u32, 0x40, 0);
            assert_eq!(consumed, 1);
            let output = sekka_context_poll_output(ctx);
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "k");
            sekka_free_string(output);
            assert_eq!(sekka_context_take_forward_key(ctx), 1);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn an_alt_letter_during_input_is_appended_without_alt_and_not_forwarded() {
        // D-185 (table row 2): during romaji input, an Alt-held letter is appended to
        // the romaji as it stands (D-03: not converted) and committed in one go;
        // nothing is forwarded. fcitx5-sekka passes the unnormalized (lowercase)
        // keysym for Alt-only keys.
        unsafe {
            let ctx = sekka_context_new();

            for ch in "Kanj".bytes() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            let consumed = sekka_context_process_key_event(ctx, b'd' as u32, MOD_ALT, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "Kanjd");
            sekka_free_string(output);

            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(preedit_string(ctx), "");

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn other_ctrl_keys_are_non_character_keys() {
        unsafe {
            let ctx = sekka_context_new();

            sekka_context_process_key_event(ctx, b'k' as u32, 0, 0);
            let consumed = sekka_context_process_key_event(ctx, b's' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            let output = sekka_context_poll_output(ctx);
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "k");
            sekka_free_string(output);
            assert_eq!(sekka_context_take_forward_key(ctx), 1);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn reset_clears_the_preedit() {
        unsafe {
            let ctx = sekka_context_new();

            sekka_context_process_key_event(ctx, b'k' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);

            sekka_context_reset(ctx);

            let preedit = sekka_context_get_preedit(ctx);
            let preedit_str = CStr::from_ptr(preedit);
            assert_eq!(preedit_str.to_str().unwrap(), "");
            sekka_free_string(preedit);

            assert_eq!(sekka_context_get_preedit_cursor_pos(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn the_cursor_position_is_returned_correctly() {
        unsafe {
            let ctx = sekka_context_new();

            // Type 'k' (accumulates in the romaji buffer).
            sekka_context_process_key_event(ctx, b'k' as u32, 0, 0);
            let pos = sekka_context_get_preedit_cursor_pos(ctx);
            assert_eq!(pos, 1); // "k" = 1 byte

            // Type 'a' -> the preedit is "ka" (still romaji).
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            let pos = sekka_context_get_preedit_cursor_pos(ctx);
            assert_eq!(pos, 2); // "ka" = 2 bytes

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_null_dictionary_path_is_handled_safely() {
        unsafe {
            let dict = sekka_file_dict_new(ptr::null(), ptr::null());
            assert!(dict.is_null());

            let dict = sekka_user_dict_new(ptr::null(), ptr::null());
            assert!(dict.is_null());
        }
    }

    // === D-64: error kinds of sekka_file_dict_new_with_error ===

    #[test]
    fn a_missing_path_yields_not_found_and_creates_nothing() {
        unsafe {
            let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
            let missing_path = tmp.path().join("does-not-exist.dict");
            let path_cstr =
                CString::new(missing_path.to_str().unwrap()).expect("failed to build the CString");

            let mut out_error: c_int = SEKKA_DICT_OK;
            let dict =
                sekka_file_dict_new_with_error(path_cstr.as_ptr(), ptr::null(), &mut out_error);

            assert!(dict.is_null());
            assert_eq!(out_error, SEKKA_DICT_ERROR_NOT_FOUND);
            assert!(
                !missing_path.exists(),
                "no empty dictionary may be created at a missing path (proof that sled's old behaviour is gone)"
            );
        }
    }

    #[test]
    fn a_file_with_a_broken_header_yields_corrupt() {
        unsafe {
            let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
            let path = tmp.path().join("corrupt.dict");
            std::fs::write(&path, [0u8; 64]).expect("failed to write");
            let path_cstr =
                CString::new(path.to_str().unwrap()).expect("failed to build the CString");

            let mut out_error: c_int = SEKKA_DICT_OK;
            let dict =
                sekka_file_dict_new_with_error(path_cstr.as_ptr(), ptr::null(), &mut out_error);

            assert!(dict.is_null());
            assert_eq!(out_error, SEKKA_DICT_ERROR_CORRUPT);
        }
    }

    #[test]
    fn a_null_out_error_does_not_crash() {
        unsafe {
            let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
            let missing_path = tmp.path().join("does-not-exist.dict");
            let path_cstr =
                CString::new(missing_path.to_str().unwrap()).expect("failed to build the CString");

            let dict =
                sekka_file_dict_new_with_error(path_cstr.as_ptr(), ptr::null(), ptr::null_mut());
            assert!(dict.is_null());
        }
    }

    #[test]
    fn a_null_path_yields_invalid_arg() {
        unsafe {
            let mut out_error: c_int = SEKKA_DICT_OK;
            let dict = sekka_file_dict_new_with_error(ptr::null(), ptr::null(), &mut out_error);

            assert!(dict.is_null());
            assert_eq!(out_error, SEKKA_DICT_ERROR_INVALID_ARG);
        }
    }

    #[test]
    fn creating_and_freeing_a_user_dictionary() {
        unsafe {
            let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
            let dict_path = tmp.path().join("test_user_dict");
            let path_cstr =
                CString::new(dict_path.to_str().unwrap()).expect("failed to build the CString");

            let dict = sekka_user_dict_new(path_cstr.as_ptr(), ptr::null());
            assert!(!dict.is_null());
            sekka_free_dictionary(dict);
        }
    }

    #[test]
    fn a_dictionary_handle_can_be_shared_by_several_contexts() {
        unsafe {
            let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
            let dict_path = tmp.path().join("shared_user_dict");
            let path_cstr =
                CString::new(dict_path.to_str().unwrap()).expect("failed to build the CString");
            let mut dict = sekka_user_dict_new(path_cstr.as_ptr(), ptr::null());
            assert!(!dict.is_null());

            let ctx1 = sekka_context_new();
            let ctx2 = sekka_context_new();
            // Setting the same handle on two contexts, and setting it again, must not double-free.
            sekka_context_set_dictionaries(ctx1, &mut dict, 1);
            sekka_context_set_dictionaries(ctx2, &mut dict, 1);
            sekka_context_set_dictionaries(ctx1, &mut dict, 1);

            // The context stays usable after the handle is freed.
            sekka_free_dictionary(dict);
            assert_eq!(sekka_context_process_key_event(ctx1, b'a' as u32, 0, 0), 1);

            // The dictionary list can be emptied.
            sekka_context_set_dictionaries(ctx2, ptr::null_mut(), 0);

            sekka_context_free(ctx1);
            sekka_context_free(ctx2);
        }
    }

    #[test]
    fn setting_dictionaries_on_a_null_context_is_safe() {
        unsafe {
            sekka_context_set_dictionaries(ptr::null_mut(), ptr::null_mut(), 0);
        }
    }

    #[test]
    fn an_uppercase_ctrl_j_also_converts() {
        unsafe {
            let ctx = sekka_context_new();
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn ctrl_j_stages_the_first_candidate_without_committing() {
        unsafe {
            let ctx = sekka_context_new();

            // Type "a" (accumulates in the romaji buffer).
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);

            // Ctrl-J places the first candidate in the preedit (no candidate window,
            // and no committed_output either; revised D-08).
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);

            // The first candidate lands in the preedit ("あ", since this is hiragana-only mode).
            let preedit = sekka_context_get_preedit(ctx);
            assert!(!preedit.is_null());
            let preedit_str = CStr::from_ptr(preedit);
            assert_eq!(preedit_str.to_str().unwrap(), "あ");
            sekka_free_string(preedit);

            // Nothing is sent to the application yet.
            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_second_ctrl_j_enters_reselection_without_any_delete_request() {
        unsafe {
            let ctx = sekka_context_new();

            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);

            // Ctrl-J only places it in the preedit and does not commit (revised D-08).
            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());

            // A second Ctrl-J in the commit display state enters reselection.
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);
            assert_eq!(sekka_context_get_candidate_index(ctx), 0);
            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());

            let preedit = sekka_context_get_preedit(ctx);
            assert!(!preedit.is_null());
            let preedit_str = CStr::from_ptr(preedit);
            assert_eq!(preedit_str.to_str().unwrap(), "か");
            sekka_free_string(preedit);

            // Ctrl-J (the uppercase keysym; fcitx5 normalizes Ctrl + letter to uppercase)
            // moves to the head of the next page (M013). The four candidates fit on one
            // page, so that is the head of the same page.
            let consumed = sekka_context_process_key_event(ctx, b'J' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(sekka_context_get_candidate_index(ctx), 0);
            assert_eq!(preedit_string(ctx), "か");

            // Select カ (a click), then Enter commits it and forwards Enter (M013).
            sekka_context_select_candidate(ctx, 1);
            assert_eq!(preedit_string(ctx), "カ");
            let consumed = sekka_context_process_key_event(ctx, 0xFF0D, 0, 0);
            assert_eq!(consumed, 1);
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "カ");
            sekka_free_string(output);
            assert_eq!(sekka_context_take_forward_key(ctx), 1);

            // The next key starts new input; nothing is left to commit.
            let consumed = sekka_context_process_key_event(ctx, b's' as u32, 0, 0);
            assert_eq!(consumed, 1);
            assert!(sekka_context_poll_output(ctx).is_null());
            let preedit = sekka_context_get_preedit(ctx);
            assert!(!preedit.is_null());
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "s");
            sekka_free_string(preedit);

            sekka_context_free(ctx);
        }
    }

    /// Types "K","a", commits immediately with Ctrl-J (「か」, since there is no
    /// dictionary) and enters reselection with a second Ctrl-J. Reselection offers
    /// four candidates: か(0), カ(1), Ｋａ(2), Ka(3).
    unsafe fn reselection_is_entered_for_ka_without_a_dictionary(ctx: *mut SekkaContextFfi) {
        unsafe {
            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            sekka_context_trigger(ctx);
            let output = sekka_context_poll_output(ctx);
            if !output.is_null() {
                sekka_free_string(output);
            }
            let entered = sekka_context_trigger(ctx);
            assert_eq!(entered, 1);
        }
    }

    /// Helper that returns the preedit of the candidate during reselection
    unsafe fn preedit_string(ctx: *mut SekkaContextFfi) -> String {
        unsafe {
            let preedit = sekka_context_get_preedit(ctx);
            assert!(!preedit.is_null());
            let preedit_str = CStr::from_ptr(preedit).to_str().unwrap().to_string();
            sekka_free_string(preedit);
            preedit_str
        }
    }

    #[test]
    fn ctrl_l_and_ctrl_e_switch_to_alphabet_candidates_during_reselection() {
        unsafe {
            let ctx = sekka_context_new();
            reselection_is_entered_for_ka_without_a_dictionary(ctx);

            // Ctrl-L (lowercase keysym) switches to the half-width alphabet candidate.
            let consumed = sekka_context_process_key_event(ctx, b'l' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(preedit_string(ctx), "Ka");

            // Ctrl-L (uppercase keysym) does the same.
            let consumed = sekka_context_process_key_event(ctx, b'L' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(preedit_string(ctx), "Ka");

            // Ctrl-E (lowercase keysym) switches to the full-width alphabet candidate.
            let consumed = sekka_context_process_key_event(ctx, b'e' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(preedit_string(ctx), "Ｋａ");

            // Ctrl-E (uppercase keysym) does the same.
            let consumed = sekka_context_process_key_event(ctx, b'E' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(preedit_string(ctx), "Ｋａ");

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn ctrl_i_ctrl_k_and_ctrl_u_switch_to_kana_candidates_during_reselection() {
        unsafe {
            let ctx = sekka_context_new();
            reselection_is_entered_for_ka_without_a_dictionary(ctx);

            // Ctrl-I (lower/uppercase) switches to the katakana candidate.
            let consumed = sekka_context_process_key_event(ctx, b'i' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(preedit_string(ctx), "カ");

            let consumed = sekka_context_process_key_event(ctx, b'I' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(preedit_string(ctx), "カ");

            // Ctrl-K (lower/uppercase) switches to the katakana candidate as well.
            let consumed = sekka_context_process_key_event(ctx, b'k' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(preedit_string(ctx), "カ");

            let consumed = sekka_context_process_key_event(ctx, b'K' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(preedit_string(ctx), "カ");

            // Ctrl-U (lower/uppercase) switches to the hiragana candidate.
            let consumed = sekka_context_process_key_event(ctx, b'u' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(preedit_string(ctx), "か");

            let consumed = sekka_context_process_key_event(ctx, b'U' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(preedit_string(ctx), "か");

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn without_kanji_candidates_ctrl_a_is_consumed_and_changes_nothing() {
        unsafe {
            let ctx = sekka_context_new();
            reselection_is_entered_for_ka_without_a_dictionary(ctx);

            // Right after entering reselection the selection is index 0 (か).
            assert_eq!(sekka_context_get_candidate_index(ctx), 0);

            // With no dictionary there are no Kanji/KanjiWithOkuri candidates. The key
            // is consumed but the selection does not change (lower and uppercase alike).
            let consumed = sekka_context_process_key_event(ctx, b'a' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(sekka_context_get_candidate_index(ctx), 0);

            let consumed = sekka_context_process_key_event(ctx, b'A' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(sekka_context_get_candidate_index(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    // === The remaining key assignments during reselection (D-09) ===

    #[test]
    fn the_next_candidate_key_in_selection_mode() {
        unsafe {
            for (keysym, modifiers) in [
                (b'n' as u32, 0x4u32),
                (b'N' as u32, 0x4u32),
                (b'j' as u32, 0x4u32),
                (b'J' as u32, 0x4u32),
            ] {
                let ctx = sekka_context_new();
                // M013: two candidates per page, so the four candidates make two pages.
                assert_eq!(sekka_context_set_selection_keys(ctx, c"as".as_ptr()), 1);
                reselection_is_entered_for_ka_without_a_dictionary(ctx);
                assert_eq!(sekka_context_get_candidate_index(ctx), 0);

                // The head of the next page, then past the last page the first page.
                let consumed = sekka_context_process_key_event(ctx, keysym, modifiers, 0);
                assert_eq!(consumed, 1);
                assert_eq!(sekka_context_get_candidate_index(ctx), 2);
                let consumed = sekka_context_process_key_event(ctx, keysym, modifiers, 0);
                assert_eq!(consumed, 1);
                assert_eq!(sekka_context_get_candidate_index(ctx), 0);
                assert_eq!(take_output(ctx), None);
                assert_eq!(sekka_context_take_forward_key(ctx), 0);

                sekka_context_free(ctx);
            }
        }
    }

    #[test]
    fn the_previous_candidate_key_in_selection_mode() {
        unsafe {
            for (keysym, modifiers) in [(b'p' as u32, 0x4u32), (b'P' as u32, 0x4u32)] {
                let ctx = sekka_context_new();
                // M013: two candidates per page, so the four candidates make two pages.
                assert_eq!(sekka_context_set_selection_keys(ctx, c"as".as_ptr()), 1);
                reselection_is_entered_for_ka_without_a_dictionary(ctx);
                assert_eq!(sekka_context_get_candidate_count(ctx), 4);

                // Before the first page the head of the last page, then the page before it.
                let consumed = sekka_context_process_key_event(ctx, keysym, modifiers, 0);
                assert_eq!(consumed, 1);
                assert_eq!(sekka_context_get_candidate_index(ctx), 2);
                let consumed = sekka_context_process_key_event(ctx, keysym, modifiers, 0);
                assert_eq!(consumed, 1);
                assert_eq!(sekka_context_get_candidate_index(ctx), 0);
                assert_eq!(take_output(ctx), None);
                assert_eq!(sekka_context_take_forward_key(ctx), 0);

                sekka_context_free(ctx);
            }
        }
    }

    #[test]
    fn the_confirm_key_in_selection_mode() {
        unsafe {
            for (keysym, modifiers) in [
                (0xFF0Du32, 0u32),
                (0xFF8Du32, 0u32),
                (b'm' as u32, 0x4u32),
                (b'M' as u32, 0x4u32),
            ] {
                let ctx = sekka_context_new();
                reselection_is_entered_for_ka_without_a_dictionary(ctx);
                // Select the next candidate (a click) and then confirm (か -> カ).
                sekka_context_select_candidate(ctx, 1);

                let consumed = sekka_context_process_key_event(ctx, keysym, modifiers, 0);
                assert_eq!(consumed, 1);

                // M013: it commits カ and forwards the key, like Enter in the commit
                // display state (the application gets the newline).
                assert_eq!(take_output(ctx), Some("カ".to_string()));
                assert_eq!(take_output(ctx), None);
                assert_eq!(preedit_string(ctx), "");

                assert_eq!(sekka_context_take_forward_key(ctx), 1);
                assert_eq!(sekka_context_get_candidate_count(ctx), 0);

                sekka_context_free(ctx);
            }
        }
    }

    #[test]
    fn the_cancel_key_in_selection_mode() {
        unsafe {
            for (keysym, modifiers) in [
                (b'g' as u32, 0x4u32),
                (b'G' as u32, 0x4u32),
                (0xFF1Bu32, 0u32),
            ] {
                let ctx = sekka_context_new();
                reselection_is_entered_for_ka_without_a_dictionary(ctx);
                // Even after advancing and then cancelling, the preedit returns to the originally committed word (か).
                sekka_context_process_key_event(ctx, b'j' as u32, 0x4, 0);

                let consumed = sekka_context_process_key_event(ctx, keysym, modifiers, 0);
                assert_eq!(consumed, 1);

                // Cancelling does not commit (the meaning changed in D-19).
                let output = sekka_context_poll_output(ctx);
                assert!(output.is_null());
                let preedit = sekka_context_get_preedit(ctx);
                assert!(!preedit.is_null());
                assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "か");
                sekka_free_string(preedit);

                assert_eq!(sekka_context_take_forward_key(ctx), 0);

                sekka_context_free(ctx);
            }
        }
    }

    #[test]
    fn an_uppercase_q_in_selection_mode_is_an_other_key() {
        unsafe {
            let ctx = sekka_context_new();
            reselection_is_entered_for_ka_without_a_dictionary(ctx);

            // An uppercase Q is not the cancel key but an "other key": it confirms with
            // the selected candidate (か) and then the same key continues as new romaji input.
            let consumed = sekka_context_process_key_event(ctx, b'Q' as u32, 0, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "か");
            sekka_free_string(output);

            let preedit = sekka_context_get_preedit(ctx);
            assert!(!preedit.is_null());
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "Q");
            sekka_free_string(preedit);

            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn other_character_keys_in_selection_mode_commit_and_continue_input() {
        // D-21: confirms that '1' (a digit), like 'g' (a letter), takes the same path
        // (confirm, then re-dispatch the same key to dispatch_input). M013: neither is
        // one of the default selection keys (`asdfjkl`), so both stay "other keys".
        unsafe {
            for (keysym, expected_preedit) in [(b'g' as u32, "g"), (b'1' as u32, "1")] {
                let ctx = sekka_context_new();
                reselection_is_entered_for_ka_without_a_dictionary(ctx);
                // Select the next candidate (a click; Ctrl-J moves by page since M013), then press a character key (カ is committed and new input begins).
                sekka_context_select_candidate(ctx, 1);

                let consumed = sekka_context_process_key_event(ctx, keysym, 0, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);

                let output = sekka_context_poll_output(ctx);
                assert!(!output.is_null(), "keysym={:#x}", keysym);
                assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "カ");
                sekka_free_string(output);

                let preedit = sekka_context_get_preedit(ctx);
                assert!(!preedit.is_null(), "keysym={:#x}", keysym);
                assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), expected_preedit);
                sekka_free_string(preedit);

                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    0,
                    "keysym={:#x}",
                    keysym
                );

                sekka_context_free(ctx);
            }
        }
    }

    #[test]
    fn other_non_character_keys_in_selection_mode_commit_and_forward() {
        // D-21: '1' (a digit) became a character key in D-20/D-21, so it was removed
        // from this list (the test
        // "other_character_keys_in_selection_mode_commit_and_continue_input" above
        // covers the character key path, digits included). BackSpace (0xFF08) was
        // removed by D-161 (Phase 9): it now has its own entry in the D-09 table
        // (see `backspace_in_selection_mode_closes_the_window_and_reverts_to_the_romaji`
        // below) instead of falling through to "other key" here.
        unsafe {
            for keysym in [0xFF53u32, 0xFF09] {
                let ctx = sekka_context_new();
                reselection_is_entered_for_ka_without_a_dictionary(ctx);
                // Select the next candidate (a click; Ctrl-J moves by page since M013), then press a non-character key (カ is committed and the key forwarded).
                sekka_context_select_candidate(ctx, 1);

                let consumed = sekka_context_process_key_event(ctx, keysym, 0, 0);
                assert_eq!(consumed, 1);

                let output = sekka_context_poll_output(ctx);
                assert!(!output.is_null());
                assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "カ");
                sekka_free_string(output);

                assert_eq!(sekka_context_take_forward_key(ctx), 1);

                sekka_context_free(ctx);
            }
        }
    }

    #[test]
    fn an_alt_key_in_selection_mode_confirms_and_is_appended_without_alt() {
        // D-185 (table row 4): in the candidate window an Alt-held printable key is
        // not matched against D-09's table (`handle_selecting_key` treats Alt as an
        // other key, even for the next-candidate `n`), so it confirms the selected
        // candidate and is appended to it, without forwarding. Until Phase 11 an
        // Alt key here confirmed and was forwarded (D-162).
        unsafe {
            let ctx = sekka_context_new();
            reselection_is_entered_for_ka_without_a_dictionary(ctx);

            let consumed = sekka_context_process_key_event(ctx, b'n' as u32, MOD_ALT, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "かn");
            sekka_free_string(output);

            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);
            assert_eq!(preedit_string(ctx), "");

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_printable_symbol_in_selection_mode_confirms_and_is_appended() {
        // D-158: a printable symbol during reselection is an "other key" (D-09)
        // that confirms the selected candidate, but instead of being forwarded
        // like `other_non_character_keys_in_selection_mode_commit_and_forward`
        // above, the symbol is appended to the confirmed candidate in a single
        // commit and the candidate window closes.
        unsafe {
            let ctx = sekka_context_new();
            reselection_is_entered_for_ka_without_a_dictionary(ctx);
            // Select the next candidate (カ) first (a click; Ctrl-J moves by page since M013).
            sekka_context_select_candidate(ctx, 1);

            let consumed = sekka_context_process_key_event(ctx, 0x28, 0, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "カ(");
            sekka_free_string(output);

            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);

            let preedit = sekka_context_get_preedit(ctx);
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "");
            sekka_free_string(preedit);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn alt_printable_keys_in_selection_mode_confirm_the_selected_candidate_and_are_appended() {
        // D-185 (table row 4) with D-09's table keys: in the candidate window an
        // Alt-held key is never matched against D-09's table (`handle_selecting_key`
        // returns false for Alt, even for Space, `n`, `q` and `j`), so `route_key`
        // confirms the selected candidate and `dispatch_input` appends the
        // character without Alt. One CommitString, no forward, window closed.
        for (keysym, ch) in [
            (b'd' as u32, "d"),
            (0x20u32, " "),
            (b'n' as u32, "n"),
            (b'q' as u32, "q"),
            (b'j' as u32, "j"),
        ] {
            unsafe {
                let ctx = sekka_context_new();
                reselection_is_entered_for_ka_without_a_dictionary(ctx);
                // Select the next candidate (カ) first (a click; Ctrl-J moves by page since M013).
                sekka_context_select_candidate(ctx, 1);

                let consumed = sekka_context_process_key_event(ctx, keysym, MOD_ALT, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);

                let output = sekka_context_poll_output(ctx);
                assert!(!output.is_null(), "keysym={:#x}", keysym);
                assert_eq!(
                    CStr::from_ptr(output).to_str().unwrap(),
                    format!("カ{}", ch),
                    "keysym={:#x}",
                    keysym
                );
                sekka_free_string(output);

                assert!(
                    sekka_context_poll_output(ctx).is_null(),
                    "a single commit only (keysym={:#x})",
                    keysym
                );
                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    0,
                    "keysym={:#x}",
                    keysym
                );
                assert_eq!(
                    sekka_context_get_candidate_count(ctx),
                    0,
                    "keysym={:#x}",
                    keysym
                );
                assert_eq!(preedit_string(ctx), "", "keysym={:#x}", keysym);

                sekka_context_free(ctx);
            }
        }
    }

    #[test]
    fn an_alt_printable_key_in_the_commit_display_state_is_appended_to_the_word() {
        // D-185 (table row 3): in the commit display state the D-12 flush commits
        // the staged word and the Alt branch appends the character without Alt, in
        // a single CommitString; nothing is forwarded (D-155) and the staged word is
        // gone afterwards.
        unsafe {
            let ctx = make_commit_display_state();

            let consumed = sekka_context_process_key_event(ctx, b'd' as u32, MOD_ALT, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "かd");
            sekka_free_string(output);

            assert!(
                sekka_context_poll_output(ctx).is_null(),
                "a single commit only"
            );
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(preedit_string(ctx), "");
            assert_eq!(
                sekka_context_trigger(ctx),
                0,
                "the staged word was consumed, so there is nothing left to reselect"
            );

            sekka_context_free(ctx);
        }
    }

    // === Exhaustive per-key-kind tests for the commit display state (VALIDATION.md Wave 0 Gap 3, Pitfall 1) ===

    /// Sends "K","a" and one Ctrl-J to reach make_commit_display_state (「か」, since
    /// there is no dictionary). Confirms poll_output is still NULL before returning
    /// the context (revised D-08).
    unsafe fn make_commit_display_state() -> *mut SekkaContextFfi {
        unsafe {
            let ctx = sekka_context_new();
            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(
                output.is_null(),
                "nothing should be committed right after Ctrl-J (revised D-08)"
            );
            ctx
        }
    }

    #[test]
    fn a_non_character_key_in_the_commit_display_state_commits_and_forwards() {
        unsafe {
            // Enter / Escape / Tab / Right arrow / Ctrl + 'a' (the non-character,
            // non-printable keys that can be pressed in the commit display state,
            // excluding Ctrl-J, the single exception of D-12). Space moved to
            // `a_space_in_the_commit_display_state_is_appended_to_the_word_and_not_forwarded`
            // with D-158 (Phase 9), since it is now a printable key that appends
            // instead of forwarding.
            for (keysym, modifiers) in [
                (0xFF0Du32, 0u32),
                (0xFF1Bu32, 0u32),
                (0xFF09u32, 0u32),
                (0xFF53u32, 0u32),
                (b'a' as u32, 0x4u32),
            ] {
                let ctx = make_commit_display_state();

                let consumed = sekka_context_process_key_event(ctx, keysym, modifiers, 0);
                assert_eq!(
                    consumed, 1,
                    "keysym={:#x} modifiers={:#x}",
                    keysym, modifiers
                );

                let output = sekka_context_poll_output(ctx);
                assert!(!output.is_null(), "keysym={:#x}", keysym);
                assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "か");
                sekka_free_string(output);

                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    1,
                    "keysym={:#x} should be forwarded to the application",
                    keysym
                );
                // The second take_forward_key is 0 (taking it resets the internal value).
                assert_eq!(sekka_context_take_forward_key(ctx), 0);

                sekka_context_free(ctx);
            }
        }
    }

    #[test]
    fn a_space_in_the_commit_display_state_is_appended_to_the_word_and_not_forwarded() {
        // D-158 (Phase 9): Space in the commit display state is appended to the
        // displayed word ("か ") in a single commit and not forwarded (moved out of
        // `a_non_character_key_in_the_commit_display_state_commits_and_forwards`).
        unsafe {
            let ctx = make_commit_display_state();

            let consumed = sekka_context_process_key_event(ctx, 0x20, 0, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "か ");
            sekka_free_string(output);

            // Confirm there is no double commit (the second poll is null).
            let output2 = sekka_context_poll_output(ctx);
            assert!(output2.is_null());

            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            let preedit = sekka_context_get_preedit(ctx);
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "");
            sekka_free_string(preedit);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_printable_symbol_in_the_commit_display_state_is_appended_to_the_word() {
        // D-158: a printable symbol other than Space (`(`) in the commit display
        // state is appended to the displayed word in a single commit, like
        // `a_space_in_the_commit_display_state_is_appended_to_the_word_and_not_forwarded`
        // above but with `(` instead of Space.
        unsafe {
            let ctx = make_commit_display_state();

            let consumed = sekka_context_process_key_event(ctx, 0x28, 0, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "か(");
            sekka_free_string(output);

            // Confirm there is no double commit (the second poll is null).
            let output2 = sekka_context_poll_output(ctx);
            assert!(output2.is_null());

            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            let preedit = sekka_context_get_preedit(ctx);
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "");
            sekka_free_string(preedit);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn backspace_in_the_commit_display_state_reverts_to_the_romaji_and_does_not_forward() {
        // D-13 used to commit the word and forward BackSpace to the application;
        // D-160 (Phase 9) replaces that with reverting to the original romaji
        // ("Ka" minus its last character, see make_commit_display_state's doc
        // comment) instead, committing nothing and forwarding nothing. A further
        // BackSpace, once the romaji is exhausted, is unconsumed (0) and reaches
        // the application as an ordinary BackSpace (the outcome still differs from
        // BackSpace while there are characters in the romaji buffer, tested
        // separately by `backspace_deletes_one_romaji_character`).
        unsafe {
            let ctx = make_commit_display_state();

            let consumed = sekka_context_process_key_event(ctx, 0xFF08, 0, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            let preedit = sekka_context_get_preedit(ctx);
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "K");
            sekka_free_string(preedit);

            let consumed = sekka_context_process_key_event(ctx, 0xFF08, 0, 0);
            assert_eq!(consumed, 1);
            let preedit = sekka_context_get_preedit(ctx);
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "");
            sekka_free_string(preedit);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            let consumed = sekka_context_process_key_event(ctx, 0xFF08, 0, 0);
            assert_eq!(consumed, 0);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn backspace_in_selection_mode_closes_the_window_and_reverts_to_the_romaji() {
        // D-161: BackSpace during reselection has its own entry in the D-09 table
        // instead of falling through to "other key". It closes the candidate
        // window and reverts to the original romaji ("Ka" minus its last
        // character), matching
        // `backspace_in_the_commit_display_state_reverts_to_the_romaji_and_does_not_forward`
        // above (D-160).
        unsafe {
            let ctx = sekka_context_new();
            reselection_is_entered_for_ka_without_a_dictionary(ctx);
            // Advance to the next candidate (カ) first.
            sekka_context_process_key_event(ctx, b'j' as u32, 0x4, 0);

            let consumed = sekka_context_process_key_event(ctx, 0xFF08, 0, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);

            let preedit = sekka_context_get_preedit(ctx);
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "K");
            sekka_free_string(preedit);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn backspace_then_retyping_after_conversion_converts_the_corrected_romaji() {
        // CONTEXT.md D-160's own example (`K a C-j BS i C-j`): after reverting to
        // the romaji with BackSpace, retyping the corrected letter and converting
        // again produces an ordinary conversion, with no leftover state from the
        // reverted word.
        unsafe {
            let ctx = make_commit_display_state();

            let consumed = sekka_context_process_key_event(ctx, 0xFF08, 0, 0);
            assert_eq!(consumed, 1);

            let consumed = sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);
            assert_eq!(consumed, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());

            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);
            let preedit = sekka_context_get_preedit(ctx);
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "き");
            sekka_free_string(preedit);
            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_character_key_in_the_commit_display_state_commits_and_starts_new_input() {
        unsafe {
            let ctx = make_commit_display_state();

            let consumed = sekka_context_process_key_event(ctx, b'd' as u32, 0, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "か");
            sekka_free_string(output);

            // A character key is not forwarded (it becomes new romaji input).
            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            let preedit = sekka_context_get_preedit(ctx);
            assert!(!preedit.is_null());
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "d");
            sekka_free_string(preedit);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_symbol_only_buffer_is_raw_committed_by_space() {
        // D-27: to type a bare symbol, the existing rule that a non-character key
        // commits the romaji buffer as it is applies unchanged. No symbol-specific
        // escape hatch is added. D-158 (Phase 9): Space is now appended to that
        // commit (". ") instead of being forwarded as a separate key.
        unsafe {
            let ctx = sekka_context_new();

            let consumed = sekka_context_process_key_event(ctx, b'.' as u32, 0, 0);
            assert_eq!(consumed, 1);
            let preedit = sekka_context_get_preedit(ctx);
            assert!(!preedit.is_null());
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), ".");
            sekka_free_string(preedit);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            let consumed = sekka_context_process_key_event(ctx, 0x20, 0, 0);
            assert_eq!(consumed, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), ". ");
            sekka_free_string(output);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_symbol_key_in_the_commit_display_state_commits_once_and_does_not_forward() {
        // D-28: pressing a symbol key in the commit display state commits the displayed
        // word exactly once, as D-12 says, and the key itself is not forwarded to the
        // application but becomes the first character of new romaji input.
        unsafe {
            let ctx = make_commit_display_state();

            let consumed = sekka_context_process_key_event(ctx, b'.' as u32, 0, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "か");
            sekka_free_string(output);

            // Confirm there is no double commit (the second poll is null).
            let output2 = sekka_context_poll_output(ctx);
            assert!(
                output2.is_null(),
                "the same word must not be committed twice"
            );

            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            let preedit = sekka_context_get_preedit(ctx);
            assert!(!preedit.is_null());
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), ".");
            sekka_free_string(preedit);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_digit_key_in_the_commit_display_state_commits_once_and_does_not_forward() {
        // D-20/D-28: pressing a digit key in the commit display state behaves like a symbol
        // key: as D-12 says it commits the displayed word exactly once, and the key itself is
        // not forwarded to the application but becomes the first character of new romaji input.
        unsafe {
            let ctx = make_commit_display_state();

            let consumed = sekka_context_process_key_event(ctx, b'1' as u32, 0, 0);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "か");
            sekka_free_string(output);

            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            let preedit = sekka_context_get_preedit(ctx);
            assert!(!preedit.is_null());
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "1");
            sekka_free_string(preedit);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn only_ctrl_j_does_not_commit_in_the_commit_display_state() {
        unsafe {
            let ctx = make_commit_display_state();

            // The single exception of D-12: Ctrl-J does not commit but enters reselection.
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);

            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());

            assert!(sekka_context_get_candidate_count(ctx) > 0);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_lone_modifier_key_does_not_commit_in_the_commit_display_state() {
        unsafe {
            for keysym in [0xFFE1u32, 0xFFE3u32] {
                let ctx = make_commit_display_state();

                let consumed = sekka_context_process_key_event(ctx, keysym, 0, 0);
                assert_eq!(consumed, 0, "keysym={:#x}", keysym);

                let output = sekka_context_poll_output(ctx);
                assert!(output.is_null());

                let preedit = sekka_context_get_preedit(ctx);
                assert!(!preedit.is_null());
                assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "か");
                sekka_free_string(preedit);

                assert_eq!(sekka_context_take_forward_key(ctx), 0);

                sekka_context_free(ctx);
            }
        }
    }

    #[test]
    fn the_word_in_the_commit_display_state_is_not_committed_twice() {
        unsafe {
            let ctx = make_commit_display_state();

            sekka_context_process_key_event(ctx, 0xFF0D, 0, 0);
            let output1 = sekka_context_poll_output(ctx);
            assert!(!output1.is_null());
            assert_eq!(CStr::from_ptr(output1).to_str().unwrap(), "か");
            sekka_free_string(output1);

            // The second poll_output is NULL (the same word is not committed twice).
            let output2 = sekka_context_poll_output(ctx);
            assert!(output2.is_null());

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn confirm_candidate_commits_the_word_in_the_commit_display_state() {
        unsafe {
            let ctx = make_commit_display_state();

            // Pinning D-15 at the C ABI level: confirm_candidate works in the commit display state too.
            sekka_context_confirm_candidate(ctx);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "か");
            sekka_free_string(output);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn confirm_candidate_during_reselection_commits_the_selected_candidate() {
        unsafe {
            let ctx = make_commit_display_state();

            // Enter reselection and select the next candidate with a click (without a dictionary, Ka gives か(0), カ(1), Ｋａ(2), Ka(3)).
            let entered = sekka_context_trigger(ctx);
            assert_eq!(entered, 1);
            sekka_context_select_candidate(ctx, 1);
            assert_eq!(sekka_context_get_candidate_index(ctx), 1);

            sekka_context_confirm_candidate(ctx);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "カ");
            sekka_free_string(output);

            sekka_context_free(ctx);
        }
    }

    // === Learning wiring (layer 2 of D-41; a full C ABI round through a real UserDict) ===

    /// The set of dictionary handles for
    /// `committing_through_a_real_dictionary_puts_it_first_next_time`. The tempdir must
    /// stay alive until the test ends (dropping it first removes the directory and sled
    /// fails), so it is returned inside the struct.
    struct RealDictHandles {
        ctx: *mut SekkaContextFfi,
        master_dict: *mut SekkaDictionaryFfi,
        user_dict: *mut SekkaDictionaryFfi,
        _master_tmp: tempfile::TempDir,
        _user_tmp: tempfile::TempDir,
    }

    /// Combines a synthetic master dictionary (the immutable format built directly with
    /// `dict_format::write_dict`, the same practice as `create_test_dict` in
    /// `immutable_dict.rs`, transcribed here because that one is confined to its own
    /// `mod tests`) with a real `UserDict` in a tempdir, and passes them to
    /// `sekka_context_set_dictionaries` with the master first and the user dictionary
    /// second (an order that fails unless the reordering of D-39 works).
    unsafe fn context_with_real_dicts(entries: &[(&str, Vec<DictEntry>)]) -> RealDictHandles {
        unsafe {
            let master_tmp = tempfile::tempdir().expect("failed to create a temporary directory");
            let master_path = master_tmp.path().join("master_dict");
            {
                let mut map: BTreeMap<String, Vec<DictEntry>> = BTreeMap::new();
                for (reading, dict_entries) in entries {
                    map.insert(reading.to_string(), dict_entries.clone());
                }
                dict_format::write_dict(&master_path, &map)
                    .expect("failed to create the test master dictionary");
            }

            let user_tmp = tempfile::tempdir().expect("failed to create a temporary directory");
            let user_path = user_tmp.path().join("user_dict");

            let master_path_cstr =
                CString::new(master_path.to_str().unwrap()).expect("failed to build the CString");
            let user_path_cstr =
                CString::new(user_path.to_str().unwrap()).expect("failed to build the CString");

            let master_dict = sekka_file_dict_new(master_path_cstr.as_ptr(), ptr::null());
            assert!(!master_dict.is_null());
            let user_dict = sekka_user_dict_new(user_path_cstr.as_ptr(), ptr::null());
            assert!(!user_dict.is_null());

            let ctx = sekka_context_new();
            assert!(!ctx.is_null());

            // Pass the master first and the user dictionary second (an order that fails
            // unless the reordering of D-39 works).
            let mut dicts = [master_dict, user_dict];
            sekka_context_set_dictionaries(ctx, dicts.as_mut_ptr(), 2);

            RealDictHandles {
                ctx,
                master_dict,
                user_dict,
                _master_tmp: master_tmp,
                _user_tmp: user_tmp,
            }
        }
    }

    #[test]
    fn committing_through_a_real_dictionary_puts_it_first_next_time() {
        unsafe {
            let entries = vec![
                DictEntry::new("．"),
                DictEntry::new("・"),
                DictEntry::new("。"),
                DictEntry::new("…"),
            ];
            let handles = context_with_real_dicts(&[(".", entries)]);
            let ctx = handles.ctx;

            // "." -> Ctrl-J enters the commit display state. Nothing is committed yet (revised D-08).
            let consumed = sekka_context_process_key_event(ctx, b'.' as u32, 0, 0);
            assert_eq!(consumed, 1);
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(
                output.is_null(),
                "nothing should be committed right after Ctrl-J (revised D-08)"
            );

            // Another Ctrl-J enters reselection and moves to the second candidate (「。」).
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);
            sekka_context_select_candidate(ctx, 2);

            let mut buf: [*mut c_char; 8] = [ptr::null_mut(); 8];
            let count = sekka_context_get_candidates(ctx, buf.as_mut_ptr(), 8, 0);
            assert!(count > 2, "count={}", count);
            assert_eq!(CStr::from_ptr(buf[2]).to_str().unwrap(), "。");
            sekka_free_candidate_list(buf.as_mut_ptr(), count);

            // confirm_candidate confirms and commits (delegated to finalize_staged; the
            // recording also runs here, D-34/D-15).
            sekka_context_confirm_candidate(ctx);
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "。");
            sekka_free_string(output);

            // Then "." -> Ctrl-J again enters reselection and 「。」 is now first in the candidate list.
            let consumed = sekka_context_process_key_event(ctx, b'.' as u32, 0, 0);
            assert_eq!(consumed, 1);
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);

            let count2 = sekka_context_get_candidate_count(ctx);
            assert!(count2 > 0);
            let mut buf2: [*mut c_char; 8] = [ptr::null_mut(); 8];
            let got2 = sekka_context_get_candidates(ctx, buf2.as_mut_ptr(), 8, 0);
            assert!(got2 > 0);
            assert_eq!(
                CStr::from_ptr(buf2[0]).to_str().unwrap(),
                "。",
                "the learned word should come first"
            );
            sekka_free_candidate_list(buf2.as_mut_ptr(), got2);

            sekka_free_dictionary(handles.master_dict);
            sekka_free_dictionary(handles.user_dict);
            sekka_context_free(ctx);
        }
    }

    /// The set of dictionary handles for `a_full_round_succeeds_even_without_a_writable_dictionary` (master only).
    struct MasterOnlyHandles {
        ctx: *mut SekkaContextFfi,
        master_dict: *mut SekkaDictionaryFfi,
        _tmp: tempfile::TempDir,
    }

    unsafe fn master_only_context(entries: &[(&str, Vec<DictEntry>)]) -> MasterOnlyHandles {
        unsafe {
            let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
            let master_path = tmp.path().join("master_dict");
            {
                let mut map: BTreeMap<String, Vec<DictEntry>> = BTreeMap::new();
                for (reading, dict_entries) in entries {
                    map.insert(reading.to_string(), dict_entries.clone());
                }
                dict_format::write_dict(&master_path, &map)
                    .expect("failed to create the test master dictionary");
            }

            let master_path_cstr =
                CString::new(master_path.to_str().unwrap()).expect("failed to build the CString");
            let master_dict = sekka_file_dict_new(master_path_cstr.as_ptr(), ptr::null());
            assert!(!master_dict.is_null());

            let ctx = sekka_context_new();
            assert!(!ctx.is_null());

            let mut dicts = [master_dict];
            sekka_context_set_dictionaries(ctx, dicts.as_mut_ptr(), 1);

            MasterOnlyHandles {
                ctx,
                master_dict,
                _tmp: tmp,
            }
        }
    }

    /// The state guard of `sekka_context_select_candidate` (01.2-REVIEW WR-02)
    ///
    /// `next_candidate` / `prev_candidate` return without doing anything when
    /// `state != Selecting`, so without the guard a non-empty candidate list plus
    /// `state != Selecting` would loop forever. That combination does not currently cross
    /// the FFI boundary (`convert_and_stage` always empties the candidates before
    /// returning), so this test pins that the function **always returns and never changes
    /// the selection** in every state reachable from the public API. A red-first test for
    /// the guard itself cannot be written as long as the invariant cannot be broken from
    /// the public API.
    #[test]
    fn select_candidate_outside_reselection_changes_nothing() {
        unsafe {
            let entries = vec![
                DictEntry::new("．"),
                DictEntry::new("・"),
                DictEntry::new("。"),
            ];
            let handles = context_with_real_dicts(&[(".", entries)]);
            let ctx = handles.ctx;

            // During input (Input): there are no candidates.
            assert_eq!(sekka_context_get_candidate_index(ctx), -1);
            sekka_context_select_candidate(ctx, 0);
            sekka_context_select_candidate(ctx, 2);
            assert_eq!(
                sekka_context_get_candidate_index(ctx),
                -1,
                "select_candidate during input creates no selection"
            );

            // Commit display state ("." -> Ctrl-J; the candidates moved into last_commit and candidates is empty).
            assert_eq!(sekka_context_process_key_event(ctx, b'.' as u32, 0, 0), 1);
            assert_eq!(sekka_context_trigger(ctx), 1);
            assert_eq!(sekka_context_get_candidate_index(ctx), -1);
            sekka_context_select_candidate(ctx, 0);
            sekka_context_select_candidate(ctx, 2);
            assert_eq!(
                sekka_context_get_candidate_index(ctx),
                -1,
                "select_candidate in the commit display state creates no selection"
            );

            // During reselection (Selecting): the only state where it does anything.
            assert_eq!(sekka_context_trigger(ctx), 1);
            assert_eq!(sekka_context_get_candidate_index(ctx), 0);
            sekka_context_select_candidate(ctx, 2);
            assert_eq!(sekka_context_get_candidate_index(ctx), 2);

            // An out-of-range index does not change the selection (and does not even enter the loop).
            let count = sekka_context_get_candidate_count(ctx);
            sekka_context_select_candidate(ctx, count);
            sekka_context_select_candidate(ctx, count + 1000);
            assert_eq!(
                sekka_context_get_candidate_index(ctx),
                2,
                "an out-of-range index does not change the selection"
            );

            // The direction back to the start (prev) also stops after the prescribed number of steps.
            sekka_context_select_candidate(ctx, 0);
            assert_eq!(sekka_context_get_candidate_index(ctx), 0);
        }
    }

    #[test]
    fn a_full_round_succeeds_even_without_a_writable_dictionary() {
        // The FFI-side check for D-35/D-37: even with no writable dictionary (UserDict)
        // passed at all, the full round "." -> Ctrl-J -> reselection -> confirm does not
        // crash and 「。」 is committed. Being unable to record does not block input.
        unsafe {
            let entries = vec![
                DictEntry::new("．"),
                DictEntry::new("・"),
                DictEntry::new("。"),
                DictEntry::new("…"),
            ];
            let handles = master_only_context(&[(".", entries)]);
            let ctx = handles.ctx;

            let consumed = sekka_context_process_key_event(ctx, b'.' as u32, 0, 0);
            assert_eq!(consumed, 1);
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);
            assert!(
                sekka_context_poll_output(ctx).is_null(),
                "nothing should be committed right after Ctrl-J (revised D-08)"
            );

            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);
            sekka_context_select_candidate(ctx, 2);

            sekka_context_confirm_candidate(ctx);
            let output = sekka_context_poll_output(ctx);
            assert!(
                !output.is_null(),
                "committing should succeed even without a writable dictionary (D-35/D-37)"
            );
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "。");
            sekka_free_string(output);

            sekka_free_dictionary(handles.master_dict);
            sekka_context_free(ctx);
        }
    }

    // === D-64/SC7: the count/free contract of sekka_context_get_candidates (folded todo) ===

    #[test]
    fn a_candidate_with_a_nul_byte_keeps_return_value_and_free_range_consistent() {
        unsafe {
            let entries = vec![
                DictEntry::new("候補1"),
                DictEntry::new("候補2"),
                DictEntry::new("候補3\u{0}"),
                DictEntry::new("候補4"),
            ];
            let handles = master_only_context(&[(".", entries)]);
            let ctx = handles.ctx;

            let consumed = sekka_context_process_key_event(ctx, b'.' as u32, 0, 0);
            assert_eq!(consumed, 1);
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);

            // The symbol branch (build_symbol_candidates) appends two full-width /
            // half-width alphabet candidates after the dictionary entries (D-05), so the
            // total is not fixed to the number of dictionary entries. The actual total is
            // taken from `get_candidate_count`, and only the order of the dictionary
            // entries (index 2 holds the NUL byte, index 3 holds 「候補4」) is pinned.
            let expected_total = sekka_context_get_candidate_count(ctx);
            assert!(
                expected_total >= 4,
                "the 4 dictionary entries should at least be among the candidates: {}",
                expected_total
            );

            let mut buf: [*mut c_char; 16] = [ptr::null_mut(); 16];
            let count = sekka_context_get_candidates(ctx, buf.as_mut_ptr(), 16, 0);

            assert_eq!(
                count, expected_total,
                "the number of written slots (including NULLs) should be returned"
            );
            assert!(
                buf[2].is_null(),
                "the slot of a candidate containing a NUL byte should be NULL"
            );
            assert!(
                !buf[3].is_null(),
                "slots after the NUL slot should still be written"
            );
            assert_eq!(CStr::from_ptr(buf[3]).to_str().unwrap(), "候補4");

            // Freeing exactly the range the return value describes does not crash (which is
            // itself the check that no allocated pointer after the NUL slot is left behind).
            sekka_free_candidate_list(buf.as_mut_ptr(), count);

            sekka_free_dictionary(handles.master_dict);
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn an_offset_at_or_past_the_candidate_count_returns_0() {
        unsafe {
            let entries = vec![DictEntry::new("候補1"), DictEntry::new("候補2")];
            let handles = master_only_context(&[(".", entries)]);
            let ctx = handles.ctx;

            let consumed = sekka_context_process_key_event(ctx, b'.' as u32, 0, 0);
            assert_eq!(consumed, 1);
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);

            let total = sekka_context_get_candidate_count(ctx);
            let mut buf: [*mut c_char; 8] = [ptr::null_mut(); 8];
            let count = sekka_context_get_candidates(ctx, buf.as_mut_ptr(), 8, total);
            assert_eq!(count, 0);

            sekka_free_dictionary(handles.master_dict);
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn max_count_larger_than_the_candidate_count_returns_only_written_slots() {
        unsafe {
            let entries = vec![DictEntry::new("候補1"), DictEntry::new("候補2")];
            let handles = master_only_context(&[(".", entries)]);
            let ctx = handles.ctx;

            let consumed = sekka_context_process_key_event(ctx, b'.' as u32, 0, 0);
            assert_eq!(consumed, 1);
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);
            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);

            let total = sekka_context_get_candidate_count(ctx);
            let mut buf: [*mut c_char; 32] = [ptr::null_mut(); 32];
            let count = sekka_context_get_candidates(ctx, buf.as_mut_ptr(), 32, 0);
            assert_eq!(
                count, total,
                "the rest of the array is untouched and only the number of written slots is returned"
            );
            sekka_free_candidate_list(buf.as_mut_ptr(), count);

            sekka_free_dictionary(handles.master_dict);
            sekka_context_free(ctx);
        }
    }

    // === SC5: measuring the keystroke count for current / before learning / after learning (01.4-03 Task 1) ===

    /// Calls `sekka_context_process_key_event` while counting the presses.
    unsafe fn press_and_count(
        ctx: *mut SekkaContextFfi,
        keysym: u32,
        modifiers: u32,
        count: &mut u32,
    ) -> c_int {
        *count += 1;
        unsafe { sekka_context_process_key_event(ctx, keysym, modifiers, 0) }
    }

    /// Calls `sekka_context_trigger` while counting the presses (D-110: a trigger press
    /// delegates to the argument-less API, but the user still makes one keystroke, so it
    /// counts as one).
    unsafe fn press_trigger_and_count(ctx: *mut SekkaContextFfi, count: &mut u32) -> c_int {
        *count += 1;
        unsafe { sekka_context_trigger(ctx) }
    }

    /// Types romaji character keys one at a time (asserting that each key is consumed).
    unsafe fn type_word(ctx: *mut SekkaContextFfi, word: &str, count: &mut u32) {
        for ch in word.chars() {
            let consumed = unsafe { press_and_count(ctx, ch as u32, 0, count) };
            assert_eq!(consumed, 1, "the character key {:?} should be consumed", ch);
        }
    }

    /// Takes one `sekka_context_poll_output` and returns it as a `String` (`None` for NULL).
    unsafe fn take_output(ctx: *mut SekkaContextFfi) -> Option<String> {
        unsafe {
            let ptr = sekka_context_poll_output(ctx);
            if ptr.is_null() {
                None
            } else {
                let s = CStr::from_ptr(ptr).to_str().unwrap().to_string();
                sekka_free_string(ptr);
                Some(s)
            }
        }
    }

    /// `measures_how_learning_changes_the_keystroke_count`
    ///
    /// SC5 (the Deferred Follow-Ups of test 4 in `01.3-UAT.md`, addressing finding 3 of
    /// `01.4-RESEARCH.md`): the numbers written in the three keystroke rows of D-25 in
    /// `01.3-CONTEXT.md` (current / before learning / after learning) are the values
    /// **this function** obtained by actually sending key events across the C ABI
    /// (`sekka_context_process_key_event`) and counting them. Whenever the numbers are in
    /// doubt, re-read this test and re-run it to reproduce them (primary evidence, so we
    /// do not repeat the failure of the old D-25, which was calculated on paper).
    ///
    /// The candidate lists for the example word 「漢字」 (reading 「かんじ」) and the
    /// symbol 「.」 are hardcoded as seed values straight from real data obtained by
    /// inspecting the built master dictionary (`share/sekka/master-dict.db`, gitignored)
    /// with `cargo run --example inspect-dict -- . かんじ` (measured 2026-09-22). The test
    /// itself never reads any build-output path, so it runs in an environment without
    /// build outputs.
    ///
    /// M013 changed the before- and after-learning sequences: the candidate window
    /// moves by page and picks a candidate with its selection key, and Enter in it
    /// commits and forwards the newline at once. Before learning, `d` (the third
    /// selection key) commits 「。」 and the following Enter, with nothing left to
    /// commit, reaches the application as it is; after learning a single Enter commits
    /// 「。」 and forwards the newline. (Until M013 both sequences needed Ctrl-J for each
    /// candidate step and Enter twice, after upstream `emacs/sekka.el:137`.) The current
    /// sequence never enters reselection, so a single Enter both commits 「.」 raw and
    /// forwards the newline.
    #[test]
    fn measures_how_learning_changes_the_keystroke_count() {
        // Real data from the built master dictionary (share/sekka/master-dict.db)
        // (2026-09-22, the stdout of `cargo run --example inspect-dict -- . かんじ`
        // transcribed as it is, keys in the order the real data stores them):
        //   .      -> [{"word":"．"},{"word":"・"},{"word":"。"},{"word":"…","annotation":"..."}]
        //   かんじ  -> [{"word":"漢字"},{"word":"幹事","annotation":"manager"},
        //               {"word":"監事","annotation":"inspector"},{"word":"感じ"},
        //               {"word":"寛治","annotation":"年号(1087-1094)"},
        //               {"word":"莞爾","annotation":"にっこり。「-と笑う」"},
        //               {"word":"完爾","annotation":"人名"},{"word":"完治","annotation":"かんち"},
        //               {"word":"官寺","annotation":"⇔私寺"},{"word":"換字"},
        //               {"word":"冠辞","annotation":"枕言葉"},{"word":"完児","annotation":"人名"}] (12 entries)
        let dot_entries = || {
            vec![
                DictEntry::new("．"),
                DictEntry::new("・"),
                DictEntry::new("。"),
                DictEntry::new("…").with_annotation("..."),
            ]
        };
        let kanji_entries = || {
            vec![
                DictEntry::new("漢字"),
                DictEntry::new("幹事").with_annotation("manager"),
                DictEntry::new("監事").with_annotation("inspector"),
                DictEntry::new("感じ"),
                DictEntry::new("寛治").with_annotation("年号(1087-1094)"),
                DictEntry::new("莞爾").with_annotation("にっこり。「-と笑う」"),
                DictEntry::new("完爾").with_annotation("人名"),
                DictEntry::new("完治").with_annotation("かんち"),
                DictEntry::new("官寺").with_annotation("⇔私寺"),
                DictEntry::new("換字"),
                DictEntry::new("冠辞").with_annotation("枕言葉"),
                DictEntry::new("完児").with_annotation("人名"),
            ]
        };

        const ENTER: u32 = 0xFF0D;

        unsafe {
            // === Current: no kuten conversion, so 「漢字.」 with a half-width dot plus a newline ===
            let mut count_gendai: u32 = 0;
            let handles =
                context_with_real_dicts(&[(".", dot_entries()), ("かんじ", kanji_entries())]);
            let ctx = handles.ctx;

            type_word(ctx, "Kanji", &mut count_gendai);

            let consumed = press_trigger_and_count(ctx, &mut count_gendai);
            assert_eq!(consumed, 1, "Ctrl-J should stage 漢字");

            let consumed = press_and_count(ctx, b'.' as u32, 0, &mut count_gendai);
            assert_eq!(
                consumed, 1,
                "「.」 should flush the staged 漢字 and land in the buffer"
            );
            let word_output = take_output(ctx).expect("漢字 should be flushed");
            assert_eq!(word_output, "漢字");

            let consumed = press_and_count(ctx, ENTER, 0, &mut count_gendai);
            assert_eq!(consumed, 1, "Enter should commit 「.」 raw (D-27/D-28)");
            let dot_output = take_output(ctx).expect("「.」 should be committed raw");
            assert_eq!(dot_output, ".");
            assert_eq!(
                sekka_context_take_forward_key(ctx),
                1,
                "in the current sequence this Enter should be forwarded to the application as a newline"
            );

            assert_eq!(
                count_gendai, 8,
                "current: 「Kanji」 (5 keys) + Ctrl-J(1) + .(1) + Enter(1) = 8 keystrokes"
            );

            sekka_free_dictionary(handles.master_dict);
            sekka_free_dictionary(handles.user_dict);
            sekka_context_free(ctx);

            // === Before learning -> after learning: two rounds on the same context and the same dictionaries ===
            // (the after-learning round depends on the state the before-learning round
            // actually learned, so it cannot use an independent context. The current round
            // above is an independent context unrelated to these two.)
            let mut count_mae: u32 = 0;
            let handles =
                context_with_real_dicts(&[(".", dot_entries()), ("かんじ", kanji_entries())]);
            let ctx = handles.ctx;

            // --- Before learning: 「漢字。」 plus a newline with an empty user dictionary ---
            type_word(ctx, "Kanji", &mut count_mae);

            let consumed = press_trigger_and_count(ctx, &mut count_mae);
            assert_eq!(consumed, 1, "Ctrl-J should stage 漢字");

            let consumed = press_and_count(ctx, b'.' as u32, 0, &mut count_mae);
            assert_eq!(
                consumed, 1,
                "「.」 should flush the staged 漢字 and land in the buffer"
            );
            let word_output = take_output(ctx).expect("漢字 should be flushed");
            assert_eq!(word_output, "漢字");

            let consumed = press_trigger_and_count(ctx, &mut count_mae);
            assert_eq!(
                consumed, 1,
                "Ctrl-J should stage the candidates of 「.」 (before learning the first one is 「．」)"
            );

            let consumed = press_trigger_and_count(ctx, &mut count_mae);
            assert_eq!(
                consumed, 1,
                "Ctrl-J should enter reselection (begin_reselect)"
            );
            assert_eq!(
                sekka_context_get_candidate_index(ctx),
                0,
                "right after reselection starts the first candidate 「．」 (index=0) should be selected"
            );

            let consumed = press_and_count(ctx, b'd' as u32, 0, &mut count_mae);
            assert_eq!(
                consumed, 1,
                "the third selection key `d` should commit 「。」 (index=2, M013)"
            );
            let dot_output = take_output(ctx).expect("「。」 should be committed");
            assert_eq!(dot_output, "。");
            assert_eq!(
                sekka_context_take_forward_key(ctx),
                0,
                "a selection key should not be forwarded"
            );

            let consumed = press_and_count(ctx, ENTER, 0, &mut count_mae);
            assert_eq!(
                consumed, 0,
                "with nothing left to commit, Enter should reach the application as it is"
            );
            assert!(take_output(ctx).is_none());

            assert_eq!(
                count_mae, 11,
                "before learning: 「Kanji」 (5) + Ctrl-J(1) + .(1) + Ctrl-J(1) + Ctrl-J(1) \
                 + d(1) + Enter(1) = 11 keystrokes"
            );

            // --- After learning: another round on the same context (「。」 has been learned) ---
            let mut count_ato: u32 = 0;

            type_word(ctx, "Kanji", &mut count_ato);

            let consumed = press_trigger_and_count(ctx, &mut count_ato);
            assert_eq!(consumed, 1, "Ctrl-J should stage 漢字");

            let consumed = press_and_count(ctx, b'.' as u32, 0, &mut count_ato);
            assert_eq!(
                consumed, 1,
                "「.」 should flush the staged 漢字 and land in the buffer"
            );
            let word_output = take_output(ctx).expect("漢字 should be flushed");
            assert_eq!(word_output, "漢字");

            let consumed = press_trigger_and_count(ctx, &mut count_ato);
            assert_eq!(
                consumed, 1,
                "Ctrl-J stages the candidates of 「.」 (learning should have moved 「。」 to the front)"
            );

            let consumed = press_trigger_and_count(ctx, &mut count_ato);
            assert_eq!(
                consumed, 1,
                "Ctrl-J should enter reselection (begin_reselect)"
            );
            assert_eq!(
                sekka_context_get_candidate_index(ctx),
                0,
                "right after reselection starts the learned 「。」 should already be first (index=0) and selected"
            );

            let mut buf: [*mut c_char; 8] = [ptr::null_mut(); 8];
            let got = sekka_context_get_candidates(ctx, buf.as_mut_ptr(), 8, 0);
            assert!(got > 0, "got={}", got);
            assert_eq!(
                CStr::from_ptr(buf[0]).to_str().unwrap(),
                "。",
                "the learned 「。」 should come first in the candidate list"
            );
            sekka_free_candidate_list(buf.as_mut_ptr(), got);

            let consumed = press_and_count(ctx, ENTER, 0, &mut count_ato);
            assert_eq!(
                consumed, 1,
                "Enter should commit 「。」 and forward a newline to the application (M013)"
            );
            let dot_output = take_output(ctx).expect("「。」 should be committed");
            assert_eq!(dot_output, "。");
            assert_eq!(
                sekka_context_take_forward_key(ctx),
                1,
                "Enter should forward a newline to the application"
            );

            assert_eq!(
                count_ato, 10,
                "after learning: 「Kanji」 (5) + Ctrl-J(1) + .(1) + Ctrl-J(1) + Ctrl-J(1) + Enter(1) \
                 = 10 keystrokes (「。」 is already first, so no selection key is needed)"
            );

            sekka_free_dictionary(handles.master_dict);
            sekka_free_dictionary(handles.user_dict);
            sekka_context_free(ctx);
        }
    }

    // === D-102: sekka_context_save_dictionaries / sekka_dictionary_save ===

    #[test]
    fn save_dictionaries_returns_nonzero_for_null() {
        unsafe {
            let result = sekka_context_save_dictionaries(ptr::null_mut());
            assert_ne!(result, 0);
        }
    }

    #[test]
    fn save_dictionaries_returns_0_without_dictionaries() {
        unsafe {
            let ctx = sekka_context_new();
            let result = sekka_context_save_dictionaries(ctx);
            assert_eq!(result, 0);
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn save_dictionaries_returns_0_with_a_user_dictionary_loaded() {
        unsafe {
            let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
            let dict_path = tmp.path().join("save_test_user_dict");
            let path_cstr =
                CString::new(dict_path.to_str().unwrap()).expect("failed to build the CString");
            let mut dict = sekka_user_dict_new(path_cstr.as_ptr(), ptr::null());
            assert!(!dict.is_null());

            let ctx = sekka_context_new();
            sekka_context_set_dictionaries(ctx, &mut dict, 1);

            let result = sekka_context_save_dictionaries(ctx);
            assert_eq!(result, 0);

            sekka_free_dictionary(dict);
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn dictionary_save_returns_nonzero_for_null() {
        unsafe {
            let result = sekka_dictionary_save(ptr::null_mut());
            assert_ne!(result, 0);
        }
    }

    #[test]
    fn dictionary_save_returns_0_for_a_user_dictionary_handle() {
        unsafe {
            let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
            let dict_path = tmp.path().join("dict_save_user_dict");
            let path_cstr =
                CString::new(dict_path.to_str().unwrap()).expect("failed to build the CString");
            let dict = sekka_user_dict_new(path_cstr.as_ptr(), ptr::null());
            assert!(!dict.is_null());

            let result = sekka_dictionary_save(dict);
            assert_eq!(result, 0);

            sekka_free_dictionary(dict);
        }
    }

    // === D-110: sekka_context_trigger (the three state branches) ===

    #[test]
    fn trigger_returns_0_for_null() {
        unsafe {
            assert_eq!(sekka_context_trigger(ptr::null_mut()), 0);
        }
    }

    #[test]
    fn trigger_converts_the_romaji_buffer_in_the_initial_state() {
        unsafe {
            let ctx = sekka_context_new();
            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);

            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);

            let preedit = sekka_context_get_preedit(ctx);
            assert!(!preedit.is_null());
            assert_eq!(CStr::from_ptr(preedit).to_str().unwrap(), "か");
            sekka_free_string(preedit);

            // As with the old Ctrl-J, nothing is committed yet (revised D-08).
            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn trigger_enters_reselection_from_the_commit_display_state() {
        unsafe {
            let ctx = make_commit_display_state();

            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);
            assert!(
                sekka_context_get_candidate_count(ctx) >= 2,
                "reselection should offer at least 2 candidates"
            );
            assert_eq!(sekka_context_get_candidate_index(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn trigger_advances_to_the_next_page_during_reselection() {
        unsafe {
            let ctx = make_commit_display_state();
            // M013: one candidate per page, so the next page is the next candidate.
            assert_eq!(sekka_context_set_selection_keys(ctx, c"a".as_ptr()), 1);

            assert_eq!(sekka_context_trigger(ctx), 1, "reselection should start");
            assert_eq!(sekka_context_get_candidate_index(ctx), 0);

            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 1);
            assert_eq!(
                sekka_context_get_candidate_index(ctx),
                1,
                "triggering again during reselection should advance to the next page (D-109, M013)"
            );

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn trigger_returns_0_with_no_buffer_and_no_last_commit() {
        unsafe {
            let ctx = sekka_context_new();

            let consumed = sekka_context_trigger(ctx);
            assert_eq!(consumed, 0);
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    #[test]
    fn trigger_does_not_carry_over_the_forward_flag() {
        unsafe {
            let ctx = sekka_context_new();
            sekka_context_process_key_event(ctx, b'k' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            // Enter commits the romaji as it is and forwards it (D-03), so forward_key becomes true.
            let consumed = sekka_context_process_key_event(ctx, 0xFF0D, 0, 0);
            assert_eq!(consumed, 1);

            // Call trigger without having called take_forward_key.
            let _ = sekka_context_trigger(ctx);
            assert_eq!(
                sekka_context_take_forward_key(ctx),
                0,
                "trigger carried over the forward flag from the previous event"
            );

            sekka_context_free(ctx);
        }
    }

    // === Word registration (D-167/D-170/D-172/D-182/REG-07, Phase 10) ===

    /// The tracer's own key-by-key sequence through the C ABI: `S e k k a`
    /// C-j C-r `S e k i` C-j `K a` C-j Enter registers "せきか" under the
    /// reading "せっか" and commits it; the next `S e k k a` C-j offers the
    /// registered word first (REG-07).
    #[test]
    fn registration_entry_registers_the_word_and_commits_it_through_the_c_abi() {
        unsafe {
            let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
            let dict_path = tmp.path().join("test_user_dict");
            let path_cstr =
                CString::new(dict_path.to_str().unwrap()).expect("failed to build the CString");
            let mut dict = sekka_user_dict_new(path_cstr.as_ptr(), ptr::null());
            assert!(!dict.is_null());

            let ctx = sekka_context_new();
            sekka_context_set_dictionaries(ctx, &mut dict, 1);

            for ch in "Sekka".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            let staged = sekka_context_trigger(ctx);
            assert_eq!(staged, 1);
            let staged_output = sekka_context_poll_output(ctx);
            assert!(
                staged_output.is_null(),
                "nothing should be committed right after Ctrl-J"
            );

            // C-r ('r', Ctrl = 0x4).
            let entered = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(entered, 1);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            let entry_output = sekka_context_poll_output(ctx);
            assert!(entry_output.is_null());
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert_eq!(reg_reading_string(ctx), "せっか");
            assert_eq!(reg_prompt_string(ctx), "登録 ");
            assert_eq!(preedit_string(ctx), "");

            for ch in "Seki".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            assert_eq!(preedit_string(ctx), "せき");

            for ch in "Ka".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            assert_eq!(preedit_string(ctx), "せきKa");
            let mid_output = sekka_context_poll_output(ctx);
            assert!(mid_output.is_null());

            sekka_context_trigger(ctx);
            assert_eq!(preedit_string(ctx), "せきか");

            let finished = sekka_context_process_key_event(ctx, 0xFF0D, 0, 0);
            assert_eq!(finished, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "せきか");
            sekka_free_string(output);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(sekka_context_is_registering(ctx), 0);

            for ch in "Sekka".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            assert_eq!(
                preedit_string(ctx),
                "せきか",
                "the word registered under せっか should be the first candidate (REG-07)"
            );

            sekka_context_free(ctx);
            sekka_free_dictionary(dict);
        }
    }

    /// Helper: returns `sekka_context_get_registration_reading` as an owned `String`.
    unsafe fn reg_reading_string(ctx: *mut SekkaContextFfi) -> String {
        unsafe {
            let reading = sekka_context_get_registration_reading(ctx);
            assert!(!reading.is_null());
            let s = CStr::from_ptr(reading).to_str().unwrap().to_string();
            sekka_free_string(reading);
            s
        }
    }

    /// Helper: returns `sekka_context_get_registration_prompt` as an owned `String`.
    unsafe fn reg_prompt_string(ctx: *mut SekkaContextFfi) -> String {
        unsafe {
            let prompt = sekka_context_get_registration_prompt(ctx);
            assert!(!prompt.is_null());
            let s = CStr::from_ptr(prompt).to_str().unwrap().to_string();
            sekka_free_string(prompt);
            s
        }
    }

    #[test]
    fn registration_getters_are_null_safe_and_empty_outside_registration() {
        unsafe {
            assert_eq!(sekka_context_is_registering(ptr::null_mut()), 0);
            assert!(sekka_context_get_registration_reading(ptr::null_mut()).is_null());
            assert!(sekka_context_get_registration_prompt(ptr::null_mut()).is_null());

            let ctx = sekka_context_new();
            assert_eq!(sekka_context_is_registering(ctx), 0);
            assert_eq!(reg_reading_string(ctx), "");
            assert_eq!(reg_prompt_string(ctx), "");

            sekka_context_free(ctx);
        }
    }

    // === D-167/D-169/D-174 entry and cancel through the C ABI (Phase 10) ===

    /// D-167: Ctrl-R also enters registration from inside the reselection
    /// window, and captures the typed reading (D-168) - not the display of
    /// whichever candidate happened to be selected.
    #[test]
    fn ctrl_r_in_selection_mode_enters_registration() {
        unsafe {
            let ctx = sekka_context_new();
            reselection_is_entered_for_ka_without_a_dictionary(ctx);
            // Select the second candidate (カ, a click) before pressing Ctrl-R.
            sekka_context_select_candidate(ctx, 1);
            assert_eq!(preedit_string(ctx), "カ");
            assert_eq!(sekka_context_get_candidate_index(ctx), 1);

            let entered = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(entered, 1);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert_eq!(
                reg_reading_string(ctx),
                "か",
                "the typed reading, not the selected candidate's display"
            );

            let consumed = sekka_context_process_key_event(ctx, 0xFF1Bu32, 0, 0);
            assert_eq!(consumed, 1);
            assert_eq!(sekka_context_is_registering(ctx), 0);
            assert_eq!(sekka_context_get_candidate_count(ctx), 4);
            assert_eq!(sekka_context_get_candidate_index(ctx), 1);
            assert_eq!(preedit_string(ctx), "カ");
            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());

            sekka_context_free(ctx);
        }
    }

    /// D-169: Ctrl-R on a shape `begin_registration` refuses (a number here)
    /// is consumed and changes nothing, whether pressed from the commit
    /// display state or from inside the candidate window.
    #[test]
    fn ctrl_r_on_a_refused_shape_is_consumed_and_changes_nothing() {
        unsafe {
            let ctx = sekka_context_new();
            for ch in "123".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            let preedit_before = preedit_string(ctx);
            assert!(!preedit_before.is_empty());

            let consumed = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());
            assert_eq!(sekka_context_is_registering(ctx), 0);
            assert_eq!(preedit_string(ctx), preedit_before);

            sekka_context_trigger(ctx);
            let count_before = sekka_context_get_candidate_count(ctx);
            assert!(count_before > 0);

            let consumed = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(sekka_context_is_registering(ctx), 0);
            assert_eq!(sekka_context_get_candidate_count(ctx), count_before);

            sekka_context_free(ctx);
        }
    }

    /// D-167 / D-03: Ctrl-R while romaji is still being typed (no staged
    /// candidate) keeps its old meaning unchanged - commit the romaji as it
    /// is and forward the key. Ctrl-R with nothing at all typed is
    /// unconsumed, same as any other Ctrl+letter with an empty buffer.
    #[test]
    fn ctrl_r_during_romaji_input_still_commits_and_forwards() {
        unsafe {
            let ctx = sekka_context_new();
            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);

            let consumed = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "Ka");
            sekka_free_string(output);
            assert_eq!(sekka_context_take_forward_key(ctx), 1);
            assert_eq!(sekka_context_is_registering(ctx), 0);

            sekka_context_free(ctx);

            let ctx = sekka_context_new();
            let consumed = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(consumed, 0);
            sekka_context_free(ctx);
        }
    }

    /// D-174 / D-179: Esc and Ctrl-G cancel registration from the commit
    /// display state (no inner candidate window open) and return exactly to
    /// the staged candidate as if Ctrl-R had never been pressed - the outer
    /// step can still be committed normally afterward.
    #[test]
    fn escape_and_ctrl_g_cancel_registration_back_to_the_staged_candidate() {
        unsafe {
            for (keysym, modifiers) in [(0xFF1Bu32, 0u32), (b'g' as u32, 0x4u32)] {
                let ctx = make_commit_display_state();
                let entered = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
                assert_eq!(entered, 1, "keysym={:#x}", keysym);

                sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
                sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);

                let consumed = sekka_context_process_key_event(ctx, keysym, modifiers, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);
                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    0,
                    "keysym={:#x}",
                    keysym
                );
                let output = sekka_context_poll_output(ctx);
                assert!(output.is_null(), "keysym={:#x}", keysym);
                assert_eq!(sekka_context_is_registering(ctx), 0, "keysym={:#x}", keysym);
                assert_eq!(preedit_string(ctx), "か", "keysym={:#x}", keysym);

                // D-162: outside registration the step continues exactly as before.
                let finished = sekka_context_process_key_event(ctx, 0xFF0D, 0, 0);
                assert_eq!(finished, 1, "keysym={:#x}", keysym);
                let output = sekka_context_poll_output(ctx);
                assert!(!output.is_null(), "keysym={:#x}", keysym);
                assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "か");
                sekka_free_string(output);
                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    1,
                    "keysym={:#x}",
                    keysym
                );

                sekka_context_free(ctx);
            }
        }
    }

    /// D-174: Esc and Ctrl-G inside the *inner* candidate window only
    /// close that window (D-09) and leave the registration session itself
    /// in place - the word being assembled reverts to what was staged
    /// before the window was entered. `q` is no longer a cancel key (M008,
    /// `q_in_the_inner_window_confirms_and_starts_new_romaji`).
    #[test]
    fn escape_and_ctrl_g_in_the_inner_window_only_close_the_window() {
        unsafe {
            for (keysym, modifiers) in [(0xFF1Bu32, 0u32), (b'g' as u32, 0x4u32)] {
                let ctx = make_commit_display_state();
                sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);

                sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
                sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
                sekka_context_trigger(ctx); // stage か
                sekka_context_trigger(ctx); // enter the inner candidate window
                sekka_context_trigger(ctx); // advance to カ

                let consumed = sekka_context_process_key_event(ctx, keysym, modifiers, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);
                let output = sekka_context_poll_output(ctx);
                assert!(output.is_null(), "keysym={:#x}", keysym);
                assert_eq!(sekka_context_is_registering(ctx), 1, "keysym={:#x}", keysym);
                assert_eq!(preedit_string(ctx), "か", "keysym={:#x}", keysym);

                sekka_context_free(ctx);
            }
        }
    }

    /// REG-05: Enter with nothing ever typed into the registration step is
    /// consumed but changes nothing - registration stays active, nothing is
    /// committed and the outer reading is unchanged.
    #[test]
    fn enter_with_an_empty_word_is_consumed_and_changes_nothing() {
        unsafe {
            let ctx = make_commit_display_state();
            sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);

            let consumed = sekka_context_process_key_event(ctx, 0xFF0D, 0, 0);
            assert_eq!(consumed, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert_eq!(reg_reading_string(ctx), "か");
            assert_eq!(preedit_string(ctx), "");

            sekka_context_free(ctx);
        }
    }

    // === REG-02 candidate delegation and Enter's 3 inner states (D-116/D-172/D-176, Phase 10) ===

    /// REG-02 / D-116 / D-173: the candidate getters, `select_candidate` and
    /// `confirm_candidate` all follow the innermost registration step. The
    /// frozen outer step's own candidates are never visible while
    /// registering, and a click-style confirm (the same call the C++ side's
    /// `SekkaCandidateList::selectAt` makes) goes into the word being
    /// assembled instead of the application.
    #[test]
    fn candidate_getters_follow_the_active_step_during_registration() {
        unsafe {
            let ctx = sekka_context_new();
            reselection_is_entered_for_ka_without_a_dictionary(ctx);
            assert_eq!(sekka_context_get_candidate_count(ctx), 4);

            let entered = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(entered, 1);
            assert_eq!(
                sekka_context_get_candidate_count(ctx),
                0,
                "the frozen outer candidates must not be visible while registering"
            );

            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);
            sekka_context_trigger(ctx); // stage き
            sekka_context_trigger(ctx); // enter the inner candidate window

            assert_eq!(sekka_context_get_candidate_count(ctx), 4);
            let mut buf: [*mut c_char; 8] = [ptr::null_mut(); 8];
            let count = sekka_context_get_candidates(ctx, buf.as_mut_ptr(), 8, 0);
            assert!(count > 0);
            assert_eq!(CStr::from_ptr(buf[0]).to_str().unwrap(), "き");
            sekka_free_candidate_list(buf.as_mut_ptr(), count);
            assert_eq!(sekka_context_get_candidate_index(ctx), 0);

            sekka_context_select_candidate(ctx, 1);
            assert_eq!(sekka_context_get_candidate_index(ctx), 1);
            assert_eq!(preedit_string(ctx), "キ");

            // The click path: select_candidate then confirm_candidate.
            sekka_context_confirm_candidate(ctx);
            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);
            assert_eq!(preedit_string(ctx), "キ");

            sekka_context_free(ctx);
        }
    }

    /// D-172: Enter from inside the inner candidate window registers
    /// whichever candidate was selected there (キ, the candidate after the
    /// first candidate き).
    #[test]
    fn enter_in_the_inner_window_registers_the_selected_candidate() {
        unsafe {
            let ctx = make_commit_display_state();
            sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);

            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);
            sekka_context_trigger(ctx); // stage き
            sekka_context_trigger(ctx); // enter the inner candidate window
            sekka_context_select_candidate(ctx, 1); // select キ (a click)
            assert_eq!(preedit_string(ctx), "キ");

            let finished = sekka_context_process_key_event(ctx, 0xFF0D, 0, 0);
            assert_eq!(finished, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "キ");
            sekka_free_string(output);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(sekka_context_is_registering(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    /// D-172: Enter from the inner commit display state (only one Ctrl-J -
    /// no candidate window entered) registers the word shown there (き).
    #[test]
    fn enter_in_the_inner_commit_display_registers_the_shown_word() {
        unsafe {
            let ctx = make_commit_display_state();
            sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);

            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);
            sekka_context_trigger(ctx); // stage き

            let finished = sekka_context_process_key_event(ctx, 0xFF0D, 0, 0);
            assert_eq!(finished, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "き");
            sekka_free_string(output);

            sekka_context_free(ctx);
        }
    }

    /// D-176 / REG-07: Enter with unconverted romaji left in the inner step
    /// registers the romaji as it is, and the registered word is found
    /// through the same reading afterward (still in the same process).
    #[test]
    fn enter_with_unconverted_romaji_registers_the_romaji_as_is() {
        unsafe {
            let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
            let dict_path = tmp.path().join("test_user_dict");
            let path_cstr =
                CString::new(dict_path.to_str().unwrap()).expect("failed to build the CString");
            let mut dict = sekka_user_dict_new(path_cstr.as_ptr(), ptr::null());
            assert!(!dict.is_null());

            let ctx = sekka_context_new();
            sekka_context_set_dictionaries(ctx, &mut dict, 1);

            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            sekka_context_trigger(ctx);

            let entered = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(entered, 1);

            for ch in "Linux".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            assert_eq!(preedit_string(ctx), "Linux");

            let finished = sekka_context_process_key_event(ctx, 0xFF0D, 0, 0);
            assert_eq!(finished, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "Linux");
            sekka_free_string(output);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            for ch in "Ka".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            assert_eq!(
                preedit_string(ctx),
                "Linux",
                "REG-07: the registered word should be the first candidate under か"
            );

            sekka_context_free(ctx);
            sekka_free_dictionary(dict);
        }
    }

    // === D-173/D-175/D-177/D-178 final key table, D-171 recursion (Phase 10, 10-03) ===

    /// D-175/D-160: BackSpace during registration first edits the innermost
    /// step exactly as it would outside registration (reverting the staged
    /// candidate to its original romaji, then editing the romaji buffer);
    /// once that step is exhausted, BackSpace deletes the last character of
    /// the word being assembled instead; once the word is empty too,
    /// BackSpace is consumed and changes nothing at all - the reading is
    /// never touched and nothing is forwarded.
    #[test]
    fn backspace_in_registration_edits_the_inner_step_then_the_word() {
        unsafe {
            let ctx = make_commit_display_state();
            let entered = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(entered, 1);

            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);
            sekka_context_trigger(ctx);
            assert_eq!(preedit_string(ctx), "き");

            let bs = sekka_context_process_key_event(ctx, 0xFF08, 0, 0);
            assert_eq!(bs, 1);
            assert_eq!(preedit_string(ctx), "K");

            sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);
            sekka_context_trigger(ctx);
            assert_eq!(preedit_string(ctx), "き");

            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            assert_eq!(preedit_string(ctx), "きKa");

            for expected in ["きK", "き", ""] {
                let bs = sekka_context_process_key_event(ctx, 0xFF08, 0, 0);
                assert_eq!(bs, 1, "expected={expected}");
                assert_eq!(preedit_string(ctx), expected, "expected={expected}");
                assert!(
                    sekka_context_poll_output(ctx).is_null(),
                    "expected={expected}"
                );
                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    0,
                    "expected={expected}"
                );
            }

            // The word is now empty too: BackSpace is consumed and changes
            // nothing at all (D-175 - the reading is never touched, nothing
            // is forwarded).
            let bs = sekka_context_process_key_event(ctx, 0xFF08, 0, 0);
            assert_eq!(bs, 1);
            assert_eq!(preedit_string(ctx), "");
            assert_eq!(reg_reading_string(ctx), "か");
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert!(sekka_context_poll_output(ctx).is_null());
            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    /// Registration cursor (M004): the cursor keys move the cursor inside
    /// the word being assembled, typing and conversion results go in at the
    /// cursor, Delete removes the character after it, and
    /// `sekka_context_get_preedit_cursor_pos` reports the display cursor as
    /// a UTF-8 byte offset (multi-byte characters included).
    #[test]
    fn registration_cursor_keys_move_insert_and_report_byte_positions() {
        unsafe {
            let ctx = make_commit_display_state();
            sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert_eq!(sekka_context_get_preedit_cursor_pos(ctx), 0);

            for ch in "Nihon".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            sekka_context_process_key_event(ctx, b'+' as u32, 0, 0);
            assert_eq!(preedit_string(ctx), "にほん+");
            assert_eq!(sekka_context_get_preedit_cursor_pos(ctx), 10);

            // (keysym, expected word, expected byte cursor)
            for (keysym, word, pos) in [
                (0xFF51u32, "にほん+", 9), // Left
                (0xFF50, "にほん+", 0),    // Home
                (0xFF50, "にほん+", 0),    // Home again: nothing changes
                (0xFF51, "にほん+", 0),    // Left at the start
                (0xFF53, "にほん+", 3),    // Right
                (0xFFFF, "にん+", 3),      // Delete removes ほ
                (0xFF98, "にん+", 6),      // KP_Right
                (0xFF96, "にん+", 3),      // KP_Left
                (0xFF9F, "に+", 3),        // KP_Delete removes ん
                (0xFF57, "に+", 4),        // End
                (0xFF57, "に+", 4),        // End again
                (0xFF53, "に+", 4),        // Right at the end
                (0xFFFF, "に+", 4),        // Delete at the end
                (0xFF95, "に+", 0),        // KP_Home
                (0xFF9C, "に+", 4),        // KP_End
                (0xFF51, "に+", 3),        // Left
            ] {
                let consumed = sekka_context_process_key_event(ctx, keysym, 0, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);
                assert_eq!(preedit_string(ctx), word, "keysym={:#x}", keysym);
                assert_eq!(
                    sekka_context_get_preedit_cursor_pos(ctx),
                    pos,
                    "keysym={:#x}",
                    keysym
                );
                assert!(sekka_context_poll_output(ctx).is_null());
                assert_eq!(sekka_context_take_forward_key(ctx), 0);
            }

            // Romaji being typed shows at the cursor, with the display cursor
            // right after it.
            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            assert_eq!(preedit_string(ctx), "にKa+");
            assert_eq!(sekka_context_get_preedit_cursor_pos(ctx), 5);

            // (What the cursor keys do while romaji is being typed, a
            // candidate is staged or the candidate window is open is pinned
            // by the `registration_cursor_keys_commit_first_*` tests below.)

            sekka_context_trigger(ctx);
            assert_eq!(preedit_string(ctx), "にか+");
            assert_eq!(sekka_context_get_preedit_cursor_pos(ctx), 6);

            // A printable key flushes the staged candidate at the cursor and
            // goes in right after it.
            sekka_context_process_key_event(ctx, b'#' as u32, 0, 0);
            assert_eq!(preedit_string(ctx), "にか#+");
            assert_eq!(sekka_context_get_preedit_cursor_pos(ctx), 7);

            // BackSpace deletes the character before the cursor.
            sekka_context_process_key_event(ctx, 0xFF08, 0, 0);
            assert_eq!(preedit_string(ctx), "にか+");
            assert_eq!(sekka_context_get_preedit_cursor_pos(ctx), 6);

            let finished = sekka_context_process_key_event(ctx, 0xFF0D, 0, 0);
            assert_eq!(finished, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "にか+");
            sekka_free_string(output);
            assert_eq!(sekka_context_is_registering(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    /// Registration cursor (M004): with Ctrl/Alt/Super held, the cursor keys
    /// keep D-177's "consumed, change nothing" behaviour.
    #[test]
    fn modified_cursor_keys_during_registration_change_nothing() {
        unsafe {
            let ctx = make_commit_display_state();
            sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            sekka_context_process_key_event(ctx, b'+' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'+' as u32, 0, 0);
            assert_eq!(sekka_context_get_preedit_cursor_pos(ctx), 2);

            for modifiers in [MOD_CTRL, MOD_ALT, MOD_SUPER] {
                for keysym in [0xFF51u32, 0xFF50, 0xFFFF] {
                    let consumed = sekka_context_process_key_event(ctx, keysym, modifiers, 0);
                    assert_eq!(consumed, 1);
                    assert_eq!(preedit_string(ctx), "++");
                    assert_eq!(sekka_context_get_preedit_cursor_pos(ctx), 2);
                    assert_eq!(sekka_context_take_forward_key(ctx), 0);
                }
            }

            sekka_context_free(ctx);
        }
    }

    /// Every registration cursor key (keysym, label), keypad twins included.
    const REGISTRATION_CURSOR_KEYS: [(u32, &str); 10] = [
        (0xFF51, "Left"),
        (0xFF96, "KP_Left"),
        (0xFF53, "Right"),
        (0xFF98, "KP_Right"),
        (0xFF50, "Home"),
        (0xFF95, "KP_Home"),
        (0xFF57, "End"),
        (0xFF9C, "KP_End"),
        (0xFFFF, "Delete"),
        (0xFF9F, "KP_Delete"),
    ];

    /// Registration with the word `+|+` (cursor between the two `+`), the
    /// reading か, no dictionary.
    unsafe fn registering_with_cursor_inside_the_word() -> *mut SekkaContextFfi {
        unsafe {
            let ctx = make_commit_display_state();
            sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            sekka_context_process_key_event(ctx, b'+' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'+' as u32, 0, 0);
            sekka_context_process_key_event(ctx, 0xFF51, 0, 0);
            assert_eq!(preedit_string(ctx), "++");
            assert_eq!(sekka_context_get_preedit_cursor_pos(ctx), 1);
            ctx
        }
    }

    /// Presses `keysym` and checks the word, the byte cursor, that the
    /// innermost step shows nothing any more, and that nothing reached the
    /// application (REG-02).
    unsafe fn press_and_expect(ctx: *mut SekkaContextFfi, keysym: u32, word: &str, pos: c_int) {
        unsafe {
            let consumed = sekka_context_process_key_event(ctx, keysym, 0, 0);
            assert_eq!(consumed, 1, "keysym={:#x}", keysym);
            assert_eq!(preedit_string(ctx), word, "keysym={:#x}", keysym);
            assert_eq!(
                sekka_context_get_preedit_cursor_pos(ctx),
                pos,
                "keysym={:#x}",
                keysym
            );
            let active = (&*ctx).ctx.active();
            assert_eq!(active.get_preedit(), "", "keysym={:#x}", keysym);
            assert!(!active.has_staged_candidate(), "keysym={:#x}", keysym);
            assert_eq!(active.state(), ConversionState::Input);
            assert!(sekka_context_poll_output(ctx).is_null());
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(sekka_context_is_registering(ctx), 1);
        }
    }

    /// M007 (SC1/E1/E2/E3): with romaji being typed, each cursor key first
    /// commits the romaji as it is (what any other non-romaji key would
    /// commit, D-03) at the cursor, then acts as it does on an idle step.
    #[test]
    fn registration_cursor_keys_commit_first_romaji_being_typed() {
        unsafe {
            // "+" | "Ka" | "+": after the commit the word is "+Ka+" with the
            // cursor at 3, right after "Ka".
            for (keysym, label) in REGISTRATION_CURSOR_KEYS {
                let ctx = registering_with_cursor_inside_the_word();
                sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
                sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
                assert_eq!(preedit_string(ctx), "+Ka+");
                let (word, pos) = match label {
                    "Left" | "KP_Left" => ("+Ka+", 2),
                    "Right" | "KP_Right" => ("+Ka+", 4),
                    "Home" | "KP_Home" => ("+Ka+", 0),
                    "End" | "KP_End" => ("+Ka+", 4),
                    _ => ("+Ka", 3),
                };
                press_and_expect(ctx, keysym, word, pos);
                sekka_context_free(ctx);
            }
        }
    }

    /// M007 (SC1/E1/E2/E3): with a converted word staged, each cursor key
    /// first commits it at the cursor (the D-12 flush), then acts. Left goes
    /// back one character from behind the committed word, which for a
    /// one-character word is right before it (E1).
    #[test]
    fn registration_cursor_keys_commit_first_a_staged_candidate() {
        unsafe {
            for (keysym, label) in REGISTRATION_CURSOR_KEYS {
                let ctx = registering_with_cursor_inside_the_word();
                sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
                sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
                sekka_context_trigger(ctx);
                assert_eq!(preedit_string(ctx), "+か+");
                assert!((&*ctx).ctx.active().has_staged_candidate());
                let (word, pos) = match label {
                    "Left" | "KP_Left" => ("+か+", 1),
                    "Right" | "KP_Right" => ("+か+", 5),
                    "Home" | "KP_Home" => ("+か+", 0),
                    "End" | "KP_End" => ("+か+", 5),
                    _ => ("+か", 4),
                };
                press_and_expect(ctx, keysym, word, pos);
                sekka_context_free(ctx);
            }
        }
    }

    /// M007 (SC1/E1/E2/E3): in the candidate window each cursor key first
    /// commits the candidate currently selected (カ, not the first candidate
    /// か), then acts.
    #[test]
    fn registration_cursor_keys_commit_first_the_selected_candidate() {
        unsafe {
            for (keysym, label) in REGISTRATION_CURSOR_KEYS {
                let ctx = registering_with_cursor_inside_the_word();
                sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
                sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
                sekka_context_trigger(ctx);
                sekka_context_trigger(ctx);
                sekka_context_select_candidate(ctx, 1);
                assert_eq!((&*ctx).ctx.active().state(), ConversionState::Selecting);
                assert_eq!(preedit_string(ctx), "+カ+");
                let (word, pos) = match label {
                    "Left" | "KP_Left" => ("+カ+", 1),
                    "Right" | "KP_Right" => ("+カ+", 5),
                    "Home" | "KP_Home" => ("+カ+", 0),
                    "End" | "KP_End" => ("+カ+", 5),
                    _ => ("+カ", 4),
                };
                press_and_expect(ctx, keysym, word, pos);
                sekka_context_free(ctx);
            }
        }
    }

    /// M007 (E2/E5): at the end of the word, Right/End/Delete commit and
    /// change nothing else; with nothing shown, every cursor key behaves as
    /// in M004 and commits nothing.
    #[test]
    fn registration_cursor_keys_commit_first_at_the_end_and_idle() {
        unsafe {
            for keysym in [0xFF53u32, 0xFF57, 0xFFFF] {
                let ctx = make_commit_display_state();
                sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
                sekka_context_process_key_event(ctx, b'+' as u32, 0, 0);
                sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
                sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
                sekka_context_trigger(ctx);
                press_and_expect(ctx, keysym, "+か", 4);
                sekka_context_free(ctx);
            }

            let ctx = registering_with_cursor_inside_the_word();
            for (keysym, word, pos) in [
                (0xFF53u32, "++", 2), // Right
                (0xFF51, "++", 1),    // Left
                (0xFF50, "++", 0),    // Home
                (0xFF57, "++", 2),    // End
                (0xFF50, "++", 0),    // Home
                (0xFFFF, "+", 0),     // Delete
            ] {
                press_and_expect(ctx, keysym, word, pos);
            }
            sekka_context_free(ctx);
        }
    }

    /// M007 (SC1, Q3): the cursor keys learn exactly like typing the next
    /// character does: the candidate selected in the candidate window is
    /// recorded in the writable dictionary and comes first next time.
    #[test]
    fn registration_cursor_keys_commit_first_and_learn_like_the_next_character() {
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );
        user_dict.record_selection("せき", "席").unwrap();
        user_dict.record_selection("せき", "石").unwrap();
        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![user_dict.clone()]);
        for ch in "Ka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert!(ctx.begin_registration());

        for ch in "Seki".chars() {
            handle_registration_key(&mut ctx, ch as u32, 0);
        }
        ctx.active_mut().process_key('\0', true);
        ctx.active_mut().process_key('\0', true);
        assert_eq!(ctx.active().state(), ConversionState::Selecting);
        assert_eq!(ctx.active().get_preedit(), "石");
        ctx.active_mut().next_candidate();
        assert_eq!(ctx.active().get_preedit(), "席");

        handle_registration_key(&mut ctx, 0xFF51, 0);
        assert_eq!(ctx.registration_word(), Some("席".to_string()));
        assert_eq!(ctx.registration_cursor_byte_pos(), Some(0));
        let entries = user_dict.lookup("せき").expect("lookup failed");
        assert_eq!(entries[0].word, "席", "{:?}", entries);
    }

    /// M007 (E4): in a nested registration the cursor keys commit and move
    /// in the innermost step only; the outer step's word and its frozen
    /// staged candidate are untouched until the inner step is registered.
    #[test]
    fn registration_cursor_keys_commit_first_in_the_innermost_step_only() {
        unsafe {
            let ctx = sekka_context_new();
            for ch in "Sekka".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            sekka_context_process_key_event(ctx, b'+' as u32, 0, 0);
            for ch in "Seki".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(reg_prompt_string(ctx), "せき 登録 ");

            sekka_context_process_key_event(ctx, b'#' as u32, 0, 0);
            for ch in "Ishi".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            assert_eq!(preedit_string(ctx), "#いし");

            // Home commits いし in the nested step, then goes to its start.
            press_and_expect(ctx, 0xFF50, "#いし", 0);
            assert_eq!(reg_prompt_string(ctx), "せき 登録 ");

            // Enter registers exactly the nested word into the outer word at
            // the outer cursor; the outer word was untouched meanwhile.
            sekka_context_process_key_event(ctx, 0xFF0D, 0, 0);
            assert_eq!(reg_prompt_string(ctx), "登録 ");
            assert_eq!(preedit_string(ctx), "+#いし");
            assert!(sekka_context_poll_output(ctx).is_null());

            sekka_context_free(ctx);
        }
    }

    /// D-177: keys that would reach the application outside registration
    /// (Tab, F keys, Ctrl + a letter not in the D-09 table, and every
    /// Alt/Super-modified key) are consumed and change nothing during
    /// registration - not even the innermost step's own staged candidate,
    /// which stays uncommitted throughout. The unmodified arrow keys, Home,
    /// End and Delete are the registration cursor keys instead (M004), which
    /// commit first (M007, `registration_cursor_keys_commit_first_*`).
    #[test]
    fn keys_forwarded_outside_registration_do_nothing_during_registration() {
        unsafe {
            let ctx = make_commit_display_state();
            sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);

            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);
            sekka_context_trigger(ctx);
            assert_eq!(preedit_string(ctx), "き");

            for (keysym, modifiers) in [
                (0xFF09u32, 0u32),      // Tab
                (0xFFBEu32, 0u32),      // F1
                (b'b' as u32, 0x4u32),  // Ctrl-B, not in the D-09 table
                (b'm' as u32, 0x4u32),  // Ctrl-M, outside the candidate window
                (b'a' as u32, 0x8u32),  // Alt-a
                (b'a' as u32, 0x40u32), // Super-a
            ] {
                let consumed = sekka_context_process_key_event(ctx, keysym, modifiers, 0);
                assert_eq!(
                    consumed, 1,
                    "keysym={:#x} modifiers={:#x}",
                    keysym, modifiers
                );
                assert!(
                    sekka_context_poll_output(ctx).is_null(),
                    "keysym={:#x} modifiers={:#x}",
                    keysym,
                    modifiers
                );
                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    0,
                    "keysym={:#x} modifiers={:#x}",
                    keysym,
                    modifiers
                );
                assert_eq!(
                    sekka_context_is_registering(ctx),
                    1,
                    "keysym={:#x} modifiers={:#x}",
                    keysym,
                    modifiers
                );
                assert_eq!(
                    preedit_string(ctx),
                    "き",
                    "keysym={:#x} modifiers={:#x}",
                    keysym,
                    modifiers
                );
                assert!(
                    (&*ctx).ctx.active().has_staged_candidate(),
                    "the inner step's staged candidate must not be committed: keysym={:#x} modifiers={:#x}",
                    keysym,
                    modifiers
                );
            }

            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            assert_eq!(preedit_string(ctx), "きK");

            let consumed = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(
                (&*ctx).ctx.active().get_preedit(),
                "K",
                "the romaji buffer must not have been converted"
            );
            assert_eq!(sekka_context_is_registering(ctx), 1);

            sekka_context_free(ctx);
        }
    }

    /// D-177/D-158: printable symbols (not romaji characters) during
    /// registration are appended to the word - even when the innermost
    /// step's own buffer is empty, matching what `commit_with_trailing_char`
    /// does outside registration - and never forwarded.
    #[test]
    fn printable_symbols_during_registration_go_into_the_word() {
        unsafe {
            let ctx = make_commit_display_state();
            sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);

            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);
            sekka_context_trigger(ctx);

            for (keysym, expected) in [(0x2Bu32, "き+"), (0x2B, "き++"), (0x20, "き++ ")] {
                let consumed = sekka_context_process_key_event(ctx, keysym, 0, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);
                assert_eq!(preedit_string(ctx), expected, "keysym={:#x}", keysym);
                assert!(
                    sekka_context_poll_output(ctx).is_null(),
                    "keysym={:#x}",
                    keysym
                );
                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    0,
                    "keysym={:#x}",
                    keysym
                );
            }

            let finished = sekka_context_process_key_event(ctx, 0xFF0D, 0, 0);
            assert_eq!(finished, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "き++ ");
            sekka_free_string(output);

            sekka_context_free(ctx);
        }
    }

    /// M013 (was D-173): Ctrl-M inside the innermost step's candidate window
    /// commits the selected candidate exactly like D-09's own table, into the
    /// word being assembled (the forward request is discarded while
    /// registering) - it does not register anything by itself, and the
    /// committed candidate can no longer be reselected (E5); a later Enter
    /// still registers the word.
    #[test]
    fn ctrl_m_in_the_inner_window_commits_into_the_word() {
        unsafe {
            let ctx = make_commit_display_state();
            sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);

            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);
            sekka_context_trigger(ctx); // stage き
            sekka_context_trigger(ctx); // enter the inner candidate window
            sekka_context_select_candidate(ctx, 1); // select キ (a click)
            assert_eq!(preedit_string(ctx), "キ");

            let consumed = sekka_context_process_key_event(ctx, b'm' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);
            assert_eq!(preedit_string(ctx), "キ");
            assert!(sekka_context_poll_output(ctx).is_null());
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            // Committed into the word: the trigger no longer reopens the window.
            sekka_context_trigger(ctx);
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);
            assert_eq!(preedit_string(ctx), "キ");

            let finished = sekka_context_process_key_event(ctx, 0xFF0D, 0, 0);
            assert_eq!(finished, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "キ");
            sekka_free_string(output);
            assert_eq!(sekka_context_is_registering(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    /// Exhaustive agreement test (D-177): for every keysym/modifier
    /// combination in the sweep, `is_selecting_table_key` agrees with
    /// whether `handle_selecting_key` actually consumes the key - keeping
    /// the pure predicate `would_forward_outside_registration` relies on
    /// from silently drifting out of step with the real D-09 table.
    #[test]
    fn selecting_table_predicate_agrees_with_handle_selecting_key() {
        let mut keysyms: Vec<u32> = (0x20..=0x7E).collect();
        keysyms.push(0xFF08);
        keysyms.push(0xFF09);
        keysyms.push(0xFF0D);
        keysyms.push(0xFF1B);
        keysyms.extend(0xFF50..=0xFF57);
        keysyms.push(0xFF8D);
        keysyms.push(0xFFBE);
        keysyms.push(0xFFFF);

        let modifier_sets = [0u32, MOD_CTRL, MOD_ALT, MOD_SUPER, MOD_CTRL | MOD_ALT];

        // The default keys, and keys with symbols (`sekka_context_set_selection_keys_v2`).
        for keys in ["asdfjkl", "asdf;:,./", "!\"#$%&'()*", "+-<=>?@[\\]"] {
            for &keysym in &keysyms {
                for &modifiers in &modifier_sets {
                    let mut c = SekkaContext::new();
                    c.set_selection_keys(keys);
                    c.process_key('K', false);
                    c.process_key('a', false);
                    c.process_key('\0', true);
                    c.process_key('\0', true);
                    assert_eq!(c.state(), ConversionState::Selecting);

                    let mut forward = false;
                    let expected = handle_selecting_key(&mut c, &mut forward, keysym, modifiers);
                    let actual = is_selecting_table_key(c.selection_keys(), keysym, modifiers);
                    assert_eq!(
                        actual, expected,
                        "keys={:?} keysym={:#x} modifiers={:#x}",
                        keys, keysym, modifiers
                    );
                }
            }
        }
    }

    /// D-171: the worked recursion example, without a dictionary - only the
    /// outermost step's Enter ever reaches the application; the inner
    /// step's Enter registers its word into the outer step's own word
    /// instead, and the prompt/reading getters reflect exactly one, then
    /// zero, nested readings.
    #[test]
    fn nested_registration_through_the_c_abi_commits_only_the_outermost_word() {
        unsafe {
            let ctx = sekka_context_new();

            for ch in "Sekka".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            let entered = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(entered, 1);

            for ch in "Seki".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            let nested = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(nested, 1);
            assert_eq!(reg_prompt_string(ctx), "せき 登録 ");
            assert_eq!(reg_reading_string(ctx), "せっか");

            for ch in "Ishi".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);

            let finished_inner = sekka_context_process_key_event(ctx, 0xFF0D, 0, 0);
            assert_eq!(finished_inner, 1);
            assert!(sekka_context_poll_output(ctx).is_null());
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert_eq!(reg_prompt_string(ctx), "登録 ");
            assert_eq!(preedit_string(ctx), "いし");

            for ch in "Ka".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);

            let finished_outer = sekka_context_process_key_event(ctx, 0xFF0D, 0, 0);
            assert_eq!(finished_outer, 1);
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "いしか");
            sekka_free_string(output);
            assert_eq!(sekka_context_is_registering(ctx), 0);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    /// D-171/D-179: Esc from inside a nested registration step cancels only
    /// that step and returns exactly to the step before its own Ctrl-R was
    /// pressed (D-179 applied recursively) - a second Esc then cancels the
    /// outer step the same way, restoring the very first commit display and
    /// committing nothing.
    #[test]
    fn nested_escape_returns_to_the_outer_step_before_ctrl_r() {
        unsafe {
            let ctx = sekka_context_new();

            for ch in "Sekka".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);

            for ch in "Seki".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);

            for ch in "Ishi".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }

            let consumed = sekka_context_process_key_event(ctx, 0xFF1B, 0, 0);
            assert_eq!(consumed, 1);
            assert_eq!(reg_prompt_string(ctx), "登録 ");
            assert_eq!(preedit_string(ctx), "せき");
            assert!(sekka_context_poll_output(ctx).is_null());

            let consumed = sekka_context_process_key_event(ctx, 0xFF1B, 0, 0);
            assert_eq!(consumed, 1);
            assert_eq!(sekka_context_is_registering(ctx), 0);
            assert_eq!(preedit_string(ctx), "せっか");
            assert!(sekka_context_poll_output(ctx).is_null());

            sekka_context_free(ctx);
        }
    }

    /// #5: Ctrl-R on okuri-ari input enters registration with the reading
    /// 「か*く」, and Enter on the word 「かく」 commits 「かく」, not 「かくく」
    /// (the okurigana the word ends with is removed before recording and
    /// added back once).
    #[test]
    fn ctrl_r_on_okuri_ari_input_registers_the_stem() {
        unsafe {
            let ctx = sekka_context_new();
            for ch in "KaKu".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);

            let consumed = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert_eq!(reg_reading_string(ctx), "か*く");

            for ch in "kaku".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            assert_eq!(sekka_context_process_key_event(ctx, 0xff0d, 0, 0), 1);
            assert_eq!(sekka_context_is_registering(ctx), 0);
            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "かく");
            sekka_free_string(output);

            sekka_context_free(ctx);
        }
    }

    /// #7: the part of the registration word being typed or converted runs
    /// from `sekka_context_get_registration_segment_start` to the cursor;
    /// the assembled rest is outside it. -1 outside registration and for NULL.
    #[test]
    fn registration_segment_start_marks_the_part_being_typed() {
        unsafe {
            assert_eq!(
                sekka_context_get_registration_segment_start(std::ptr::null_mut()),
                -1
            );
            let ctx = sekka_context_new();
            assert_eq!(sekka_context_get_registration_segment_start(ctx), -1);
            for ch in "Sekka".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(sekka_context_get_registration_segment_start(ctx), 0);
            assert_eq!(sekka_context_get_preedit_cursor_pos(ctx), 0);

            for ch in "ishi".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            assert_eq!(preedit_string(ctx), "ishi");
            assert_eq!(sekka_context_get_registration_segment_start(ctx), 0);
            assert_eq!(sekka_context_get_preedit_cursor_pos(ctx), 4);

            sekka_context_trigger(ctx);
            assert_eq!(preedit_string(ctx), "いし");
            assert_eq!(sekka_context_get_registration_segment_start(ctx), 0);
            assert_eq!(
                sekka_context_get_preedit_cursor_pos(ctx),
                "いし".len() as c_int
            );

            for ch in "bi".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            assert_eq!(preedit_string(ctx), "いしbi");
            assert_eq!(
                sekka_context_get_registration_segment_start(ctx),
                "いし".len() as c_int
            );
            assert_eq!(
                sekka_context_get_preedit_cursor_pos(ctx),
                "いしbi".len() as c_int
            );

            // Home moves the cursor to the start of the word: the typed romaji
            // is committed into the word first, so nothing is being typed.
            sekka_context_process_key_event(ctx, 0xff50, 0, 0);
            assert_eq!(preedit_string(ctx), "いしbi");
            assert_eq!(sekka_context_get_registration_segment_start(ctx), 0);
            assert_eq!(sekka_context_get_preedit_cursor_pos(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    /// D-171/D-169: Ctrl-R on a shape `begin_registration` refuses, pressed
    /// from inside an already-active registration step, is consumed and
    /// changes nothing at all - in particular it does not open a second,
    /// nested level.
    #[test]
    fn ctrl_r_inside_registration_on_a_refused_shape_changes_nothing() {
        unsafe {
            let ctx = sekka_context_new();

            for ch in "Sekka".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);

            for ch in "123".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);

            let consumed = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(consumed, 1);
            assert_eq!(reg_prompt_string(ctx), "登録 ");
            assert!(sekka_context_poll_output(ctx).is_null());
            assert_eq!(sekka_context_is_registering(ctx), 1);

            sekka_context_free(ctx);
        }
    }

    // === D-15 / D-180 / D-181: `finalize_for_reset` through the C ABI (Phase 10, 10-04) ===

    /// D-181: an explicit reset commits only the outermost step's typed
    /// reading (D-168) - not the candidate that was selected when Ctrl-R was
    /// pressed ("セッカ") and not the word being assembled ("Ki") - and ends
    /// registration entirely. A NULL pointer does not crash.
    #[test]
    fn finalize_for_reset_commits_the_reading_and_ends_registration() {
        unsafe {
            sekka_context_finalize_for_reset(ptr::null_mut());

            let ctx = sekka_context_new();
            for ch in "Sekka".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            // Ctrl-J stages the first candidate (せっか, no dictionary set).
            sekka_context_trigger(ctx);
            // Ctrl-K switches the staged candidate to its katakana (セッカ, M008)
            // without committing it (Enter in the candidate window commits since
            // M013, so it no longer leaves a selection staged).
            let switched = sekka_context_process_key_event(ctx, b'K' as u32, 0x4, 0);
            assert_eq!(switched, 1);
            assert!(sekka_context_poll_output(ctx).is_null());
            assert_eq!(preedit_string(ctx), "セッカ");

            let entered = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(entered, 1);
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert_eq!(
                reg_reading_string(ctx),
                "せっか",
                "the typed reading (D-168), not the selected candidate's display"
            );

            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);

            sekka_context_finalize_for_reset(ctx);

            let output = sekka_context_poll_output(ctx);
            assert!(!output.is_null());
            assert_eq!(CStr::from_ptr(output).to_str().unwrap(), "せっか");
            sekka_free_string(output);
            assert_eq!(sekka_context_is_registering(ctx), 0);
            assert_eq!(preedit_string(ctx), "");
            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            sekka_context_free(ctx);
        }
    }

    /// D-180: a real focus loss (`sekka_context_reset`) during registration
    /// commits nothing at all - not even the outermost step's reading - and
    /// ends registration.
    #[test]
    fn reset_during_registration_commits_nothing() {
        unsafe {
            let ctx = make_commit_display_state();

            let entered = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(entered, 1);
            assert_eq!(sekka_context_is_registering(ctx), 1);

            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);

            sekka_context_reset(ctx);

            let output = sekka_context_poll_output(ctx);
            assert!(output.is_null());
            assert_eq!(sekka_context_is_registering(ctx), 0);
            assert_eq!(preedit_string(ctx), "");

            sekka_context_free(ctx);
        }
    }

    /// REG-10: `reset()` (via `reloadDictionaries`' own
    /// `sekka_context_set_dictionaries` path) releases every dictionary Arc a
    /// nested registration step was holding, so the same user dictionary
    /// path can be reopened - it stays locked as long as the context or its
    /// inner registration step still holds it.
    #[test]
    fn set_dictionaries_during_registration_drops_the_inner_steps() {
        unsafe {
            let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
            let dict_path = tmp.path().join("registration_user_dict");
            let path_cstr =
                CString::new(dict_path.to_str().unwrap()).expect("failed to build the CString");
            let mut dict = sekka_user_dict_new(path_cstr.as_ptr(), ptr::null());
            assert!(!dict.is_null());

            let ctx = sekka_context_new();
            sekka_context_set_dictionaries(ctx, &mut dict, 1);

            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            sekka_context_trigger(ctx);

            let entered = sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);
            assert_eq!(entered, 1);

            // The inner registration step converts its own input, inheriting
            // an Arc clone of the same dictionary list (begin_registration).
            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);
            sekka_context_trigger(ctx);

            // Releases only the caller's own handle - the context and its
            // inner registration step still hold their own Arc clones.
            sekka_free_dictionary(dict);

            // Contrast: the same path is still locked by sled (this test has
            // teeth - if this is NOT NULL, the premise above no longer
            // holds; stop and report rather than continuing on a false
            // assumption).
            let still_locked = sekka_user_dict_new(path_cstr.as_ptr(), ptr::null());
            assert!(
                still_locked.is_null(),
                "the context and its inner registration step should still hold the dictionary Arc"
            );

            // reloadDictionaries' own path: reset() drops the nested
            // registration session (and its Arc clone), then the empty
            // dictionary list replaces the context's own clone.
            sekka_context_set_dictionaries(ctx, ptr::null_mut(), 0);
            assert_eq!(sekka_context_is_registering(ctx), 0);

            let reopened = sekka_user_dict_new(path_cstr.as_ptr(), ptr::null());
            assert!(
                !reopened.is_null(),
                "every dictionary Arc should have been released by now"
            );
            sekka_free_dictionary(reopened);

            sekka_context_free(ctx);
        }
    }

    // === M005: the prefix/suffix marker `>` through the key routing ===

    #[test]
    fn the_marker_with_an_empty_buffer_is_buffered_and_not_handed_to_the_application() {
        // E3: `>` on nothing is consumed into the buffer; a following space commits
        // `> ` exactly as the forwarded `>` plus space used to produce (SC3/N1).
        unsafe {
            let ctx = sekka_context_new();
            assert_eq!(sekka_context_process_key_event(ctx, 0x3E, 0, 0), 1);
            assert_eq!(preedit_string(ctx), ">");
            assert_eq!(take_output(ctx), None);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            assert_eq!(sekka_context_process_key_event(ctx, 0x20, 0, 0), 1);
            assert_eq!(take_output(ctx), Some("> ".to_string()));
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(preedit_string(ctx), "");
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn the_marker_after_romaji_is_buffered_and_committed_as_typed_without_ctrl_j() {
        // SC3/N1: `a>b` + space commits `a>b `, the same text D-158 committed before.
        unsafe {
            let ctx = sekka_context_new();
            for keysym in [b'a' as u32, 0x3E, b'b' as u32] {
                assert_eq!(sekka_context_process_key_event(ctx, keysym, 0, 0), 1);
                assert_eq!(take_output(ctx), None);
            }
            assert_eq!(preedit_string(ctx), "a>b");
            assert_eq!(sekka_context_process_key_event(ctx, 0x20, 0, 0), 1);
            assert_eq!(take_output(ctx), Some("a>b ".to_string()));
            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            // Enter (D-03) still commits the buffer as typed and forwards Enter.
            sekka_context_process_key_event(ctx, b'k' as u32, 0, 0);
            sekka_context_process_key_event(ctx, 0x3E, 0, 0);
            assert_eq!(sekka_context_process_key_event(ctx, 0xFF0D, 0, 0), 1);
            assert_eq!(take_output(ctx), Some("k>".to_string()));
            assert_eq!(sekka_context_take_forward_key(ctx), 1);
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn the_marker_on_a_staged_word_commits_it_and_starts_a_suffix_reading() {
        // E4: the D-12 flush commits the staged word at the `>`, and the `>` waits in
        // the buffer; Ctrl-J then converts the marked reading.
        unsafe {
            let ctx = make_commit_display_state();
            assert_eq!(preedit_string(ctx), "か");
            assert_eq!(sekka_context_process_key_event(ctx, 0x3E, 0, 0), 1);
            assert_eq!(take_output(ctx), Some("か".to_string()));
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(preedit_string(ctx), ">");

            for ch in "teki".bytes() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            assert_eq!(preedit_string(ctx), ">teki");
            assert_eq!(sekka_context_trigger(ctx), 1);
            // No dictionary: the first generated candidate (hiragana of >てき).
            assert_eq!(preedit_string(ctx), ">てき");
            assert_eq!(take_output(ctx), None);
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn the_marker_in_the_candidate_window_confirms_the_selection_and_is_buffered() {
        // D-09 miss: the selected candidate is confirmed and committed by the D-12
        // flush, then `>` is buffered.
        unsafe {
            let ctx = make_commit_display_state();
            sekka_context_trigger(ctx); // reselection
            sekka_context_select_candidate(ctx, 1); // カ (a click)
            assert_eq!(preedit_string(ctx), "カ");
            assert_eq!(sekka_context_process_key_event(ctx, 0x3E, 0, 0), 1);
            assert_eq!(take_output(ctx), Some("カ".to_string()));
            assert_eq!(preedit_string(ctx), ">");
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn the_marker_with_modifiers_and_the_full_width_marker_keep_their_paths() {
        // E5: the full-width ＞ (Unicode keysym 0x100FF1E) is not the marker: it stays
        // on the D-03 commit-and-forward path. Alt-> keeps D-185, Ctrl-> keeps D-03.
        unsafe {
            let ctx = sekka_context_new();
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            assert_eq!(sekka_context_process_key_event(ctx, 0x100FF1E, 0, 0), 1);
            assert_eq!(take_output(ctx), Some("a".to_string()));
            assert_eq!(sekka_context_take_forward_key(ctx), 1);
            sekka_context_free(ctx);

            let ctx = sekka_context_new();
            assert_eq!(sekka_context_process_key_event(ctx, 0x3E, MOD_ALT, 0), 1);
            assert_eq!(take_output(ctx), Some(">".to_string()));
            assert_eq!(preedit_string(ctx), "");
            sekka_context_free(ctx);

            let ctx = sekka_context_new();
            assert_eq!(sekka_context_process_key_event(ctx, 0x3E, MOD_CTRL, 0), 0);
            assert_eq!(take_output(ctx), None);
            assert_eq!(preedit_string(ctx), "");
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn the_slash_separator_still_holds_after_a_marked_buffer() {
        // N2: `/` with something in the buffer commits it as typed and holds the `/`.
        unsafe {
            let ctx = sekka_context_new();
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            sekka_context_process_key_event(ctx, 0x3E, 0, 0);
            assert_eq!(sekka_context_process_key_event(ctx, 0x2F, 0, 0), 1);
            assert_eq!(take_output(ctx), Some("a>".to_string()));
            assert_eq!(preedit_string(ctx), "/");
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn the_marker_during_registration_keeps_going_into_the_word() {
        // Out of scope (M5): inside word registration `>` keeps its D-158/D-177
        // handling - appended to what the inner step commits, or inserted into the
        // word when the inner step has nothing.
        unsafe {
            let ctx = make_commit_display_state();
            sekka_context_process_key_event(ctx, b'r' as u32, 0x4, 0);

            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);
            sekka_context_trigger(ctx);
            assert_eq!(sekka_context_process_key_event(ctx, 0x3E, 0, 0), 1);
            assert_eq!(preedit_string(ctx), "き>");
            assert_eq!(sekka_context_process_key_event(ctx, 0x3E, 0, 0), 1);
            assert_eq!(preedit_string(ctx), "き>>");
            sekka_context_process_key_event(ctx, b'k' as u32, 0, 0);
            assert_eq!(sekka_context_process_key_event(ctx, 0x3E, 0, 0), 1);
            assert_eq!(preedit_string(ctx), "き>>k>");
            assert_eq!(take_output(ctx), None);

            assert_eq!(sekka_context_process_key_event(ctx, 0xFF0D, 0, 0), 1);
            assert_eq!(take_output(ctx), Some("き>>k>".to_string()));
            sekka_context_free(ctx);
        }
    }

    // === M008: staged kana switch and the reselection Space/`q` ===

    /// M008 (SC1): Ctrl-U, Ctrl-I and Ctrl-K (either letter case) in the
    /// commit display state switch the staged candidate to hiragana or
    /// katakana without opening the candidate window. Nothing is committed or
    /// forwarded, a repeated key changes nothing (E3), and the next key
    /// commits the switched word through the usual D-12 flush.
    #[test]
    fn ctrl_u_i_k_in_the_commit_display_state_switch_the_staged_candidate() {
        unsafe {
            let ctx = make_commit_display_state();
            assert_eq!(preedit_string(ctx), "か");

            for (keysym, expected) in [
                (b'k' as u32, "カ"),
                (b'k' as u32, "カ"),
                (b'u' as u32, "か"),
                (b'u' as u32, "か"),
                (b'i' as u32, "カ"),
                (b'U' as u32, "か"),
                (b'I' as u32, "カ"),
                (b'u' as u32, "か"),
                (b'K' as u32, "カ"),
            ] {
                let consumed = sekka_context_process_key_event(ctx, keysym, MOD_CTRL, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);
                assert_eq!(take_output(ctx), None, "keysym={:#x}", keysym);
                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    0,
                    "keysym={:#x}",
                    keysym
                );
                assert_eq!(
                    sekka_context_get_candidate_count(ctx),
                    0,
                    "keysym={:#x}",
                    keysym
                );
                assert_eq!(preedit_string(ctx), expected, "keysym={:#x}", keysym);
                assert!((&*ctx).ctx.has_staged_candidate(), "keysym={:#x}", keysym);
            }

            // The next key commits the switched word and starts new romaji.
            let consumed = sekka_context_process_key_event(ctx, b'd' as u32, 0, 0);
            assert_eq!(consumed, 1);
            assert_eq!(take_output(ctx), Some("カ".to_string()));
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(preedit_string(ctx), "d");

            sekka_context_free(ctx);
        }
    }

    /// M008 (SC1): a Space after the switch commits the switched word with
    /// the space appended (D-158), in a single CommitString, not forwarded.
    #[test]
    fn space_after_the_staged_switch_commits_the_switched_word_with_a_space() {
        unsafe {
            let ctx = make_commit_display_state();
            assert_eq!(
                sekka_context_process_key_event(ctx, b'k' as u32, MOD_CTRL, 0),
                1
            );
            assert_eq!(sekka_context_process_key_event(ctx, 0x20, 0, 0), 1);
            assert_eq!(take_output(ctx), Some("カ ".to_string()));
            assert_eq!(take_output(ctx), None);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(preedit_string(ctx), "");
            sekka_context_free(ctx);
        }
    }

    /// M008 (E1): Ctrl-J after the switch opens the candidate window with the
    /// switched candidate selected (`begin_reselect` starts from
    /// `last_commit.index`).
    #[test]
    fn reselection_after_the_staged_switch_starts_from_the_switched_candidate() {
        unsafe {
            let ctx = make_commit_display_state();
            assert_eq!(
                sekka_context_process_key_event(ctx, b'k' as u32, MOD_CTRL, 0),
                1
            );
            assert_eq!(sekka_context_trigger(ctx), 1);
            assert!(sekka_context_get_candidate_count(ctx) > 1);
            // か(0), カ(1), Ｋａ(2), Ka(3).
            assert_eq!(sekka_context_get_candidate_index(ctx), 1);
            assert_eq!(preedit_string(ctx), "カ");
            assert_eq!(take_output(ctx), None);
            sekka_context_free(ctx);
        }
    }

    /// M008 (E2): BackSpace after the switch reverts to the original romaji
    /// minus its last character (D-160), committing nothing.
    #[test]
    fn backspace_after_the_staged_switch_reverts_to_the_original_romaji() {
        unsafe {
            let ctx = make_commit_display_state();
            assert_eq!(
                sekka_context_process_key_event(ctx, b'u' as u32, MOD_CTRL, 0),
                1
            );
            assert_eq!(
                sekka_context_process_key_event(ctx, b'k' as u32, MOD_CTRL, 0),
                1
            );
            assert_eq!(sekka_context_process_key_event(ctx, 0xFF08, 0, 0), 1);
            assert_eq!(take_output(ctx), None);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(preedit_string(ctx), "K");
            assert!(!(&*ctx).ctx.has_staged_candidate());
            sekka_context_free(ctx);
        }
    }

    /// M008 (E4): when the staged word has no candidate of the requested kind
    /// (digits only build kanji-kind candidates), Ctrl-U/I/K are still
    /// consumed and change nothing: no commit, no forward, same preedit.
    #[test]
    fn staged_switch_without_a_candidate_of_that_kind_changes_nothing() {
        unsafe {
            let ctx = sekka_context_new();
            for ch in "123".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            assert_eq!(sekka_context_trigger(ctx), 1);
            let before = preedit_string(ctx);
            assert!(!before.is_empty());

            for keysym in [b'u' as u32, b'i' as u32, b'k' as u32] {
                let consumed = sekka_context_process_key_event(ctx, keysym, MOD_CTRL, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);
                assert_eq!(take_output(ctx), None, "keysym={:#x}", keysym);
                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    0,
                    "keysym={:#x}",
                    keysym
                );
                assert_eq!(preedit_string(ctx), before, "keysym={:#x}", keysym);
                assert!((&*ctx).ctx.has_staged_candidate(), "keysym={:#x}", keysym);
            }

            // Still the same staged word: the next key commits it.
            assert_eq!(sekka_context_process_key_event(ctx, 0xFF0D, 0, 0), 1);
            assert_eq!(take_output(ctx), Some(before));
            assert_eq!(sekka_context_take_forward_key(ctx), 1);
            sekka_context_free(ctx);
        }
    }

    /// M008 (N1): the other Ctrl + letter keys in the commit display state
    /// (Ctrl-A, Ctrl-B) keep D-12: commit the staged word and forward the key.
    #[test]
    fn other_ctrl_letters_in_the_commit_display_state_still_commit_and_forward() {
        unsafe {
            for keysym in [b'a' as u32, b'b' as u32] {
                let ctx = make_commit_display_state();
                let consumed = sekka_context_process_key_event(ctx, keysym, MOD_CTRL, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);
                assert_eq!(
                    take_output(ctx),
                    Some("か".to_string()),
                    "keysym={:#x}",
                    keysym
                );
                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    1,
                    "keysym={:#x}",
                    keysym
                );
                sekka_context_free(ctx);
            }
        }
    }

    /// Ctrl-L and Ctrl-E in the commit display state switch the staged
    /// candidate to its half-width and full-width alphabet candidate, like
    /// Ctrl-U/I/K, instead of committing and forwarding: nothing is committed
    /// or forwarded and the next key commits the switched word.
    #[test]
    fn ctrl_l_e_in_the_commit_display_state_switch_the_staged_candidate() {
        unsafe {
            for (keysym, expected) in [(b'l' as u32, "Ka"), (b'e' as u32, "Ｋａ")] {
                let ctx = make_commit_display_state();
                let consumed = sekka_context_process_key_event(ctx, keysym, MOD_CTRL, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);
                assert_eq!(take_output(ctx), None, "keysym={:#x}", keysym);
                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    0,
                    "keysym={:#x}",
                    keysym
                );
                assert_eq!(preedit_string(ctx), expected, "keysym={:#x}", keysym);
                assert!((&*ctx).ctx.has_staged_candidate(), "keysym={:#x}", keysym);
                assert_eq!(sekka_context_get_candidate_count(ctx), 0);

                assert_eq!(sekka_context_process_key_event(ctx, 0xFF0D, 0, 0), 1);
                assert_eq!(take_output(ctx), Some(expected.to_string()));
                sekka_context_free(ctx);
            }
        }
    }

    /// The kind keys on the romaji being typed convert it straight to that
    /// kind, leaving the same commit display state as Ctrl-J and then the key:
    /// nothing is committed or forwarded, the window stays closed, BackSpace
    /// reverts to the romaji and the next key commits the word.
    #[test]
    fn kind_keys_on_romaji_convert_straight_to_that_kind() {
        unsafe {
            for (keysym, expected) in [
                (b'u' as u32, "か"),
                (b'i' as u32, "カ"),
                (b'k' as u32, "カ"),
                (b'l' as u32, "Ka"),
                (b'e' as u32, "Ｋａ"),
            ] {
                let ctx = sekka_context_new();
                sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
                sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
                let consumed = sekka_context_process_key_event(ctx, keysym, MOD_CTRL, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);
                assert_eq!(take_output(ctx), None, "keysym={:#x}", keysym);
                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    0,
                    "keysym={:#x}",
                    keysym
                );
                assert_eq!(preedit_string(ctx), expected, "keysym={:#x}", keysym);
                assert!((&*ctx).ctx.has_staged_candidate(), "keysym={:#x}", keysym);
                assert_eq!(sekka_context_get_candidate_count(ctx), 0);

                // The next key commits the word, like after Ctrl-J.
                assert_eq!(sekka_context_process_key_event(ctx, 0xFF0D, 0, 0), 1);
                assert_eq!(take_output(ctx), Some(expected.to_string()));
                assert_eq!(sekka_context_take_forward_key(ctx), 1);
                sekka_context_free(ctx);

                // BackSpace reverts to the romaji (minus its last character).
                let ctx = sekka_context_new();
                sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
                sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
                sekka_context_process_key_event(ctx, keysym, MOD_CTRL, 0);
                assert_eq!(sekka_context_process_key_event(ctx, 0xFF08, 0, 0), 1);
                assert_eq!(preedit_string(ctx), "K", "keysym={:#x}", keysym);
                assert_eq!(take_output(ctx), None);
                sekka_context_free(ctx);
            }
        }
    }

    /// The kind keys on romaji then Ctrl-J open the candidate window at the
    /// switched candidate, exactly as Ctrl-J, the kind key and Ctrl-J would.
    #[test]
    fn ctrl_j_after_a_kind_key_on_romaji_reselects_from_the_switched_candidate() {
        unsafe {
            let direct = sekka_context_new();
            let via_ctrl_j = sekka_context_new();
            for ctx in [direct, via_ctrl_j] {
                sekka_context_process_key_event(ctx, b'k' as u32, 0, 0);
                sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            }
            sekka_context_process_key_event(direct, b'i' as u32, MOD_CTRL, 0);
            sekka_context_trigger(via_ctrl_j);
            sekka_context_process_key_event(via_ctrl_j, b'i' as u32, MOD_CTRL, 0);
            assert_eq!(preedit_string(direct), preedit_string(via_ctrl_j));

            for ctx in [direct, via_ctrl_j] {
                assert_eq!(sekka_context_trigger(ctx), 1);
            }
            assert!(sekka_context_get_candidate_count(direct) > 0);
            assert_eq!(
                sekka_context_get_candidate_index(direct),
                sekka_context_get_candidate_index(via_ctrl_j)
            );
            assert_eq!(preedit_string(direct), "カ");
            sekka_context_free(direct);
            sekka_context_free(via_ctrl_j);
        }
    }

    /// With no candidate of that kind, a kind key on the romaji is consumed and
    /// changes nothing: the romaji stays as typed, nothing is staged, committed
    /// or forwarded. A lone held `/` is consumed the same way.
    #[test]
    fn kind_keys_on_romaji_with_no_such_candidate_change_nothing() {
        unsafe {
            for keysym in [b'u' as u32, b'i' as u32, b'k' as u32] {
                let ctx = sekka_context_new();
                for ch in "123".chars() {
                    sekka_context_process_key_event(ctx, ch as u32, 0, 0);
                }
                let consumed = sekka_context_process_key_event(ctx, keysym, MOD_CTRL, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);
                assert_eq!(take_output(ctx), None, "keysym={:#x}", keysym);
                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    0,
                    "keysym={:#x}",
                    keysym
                );
                assert_eq!(preedit_string(ctx), "123", "keysym={:#x}", keysym);
                assert!(!(&*ctx).ctx.has_staged_candidate(), "keysym={:#x}", keysym);
                sekka_context_free(ctx);
            }
            for keysym in [
                b'u' as u32,
                b'i' as u32,
                b'k' as u32,
                b'l' as u32,
                b'e' as u32,
            ] {
                let ctx = sekka_context_new();
                sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
                sekka_context_process_key_event(ctx, b'/' as u32, 0, 0);
                assert_eq!(take_output(ctx), Some("a".to_string()));
                let consumed = sekka_context_process_key_event(ctx, keysym, MOD_CTRL, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);
                assert_eq!(take_output(ctx), None, "keysym={:#x}", keysym);
                assert_eq!(preedit_string(ctx), "/", "keysym={:#x}", keysym);
                sekka_context_free(ctx);
            }
        }
    }

    /// A held `/` is left out of a kind key's conversion, as Ctrl-J leaves it
    /// out, and BackSpace puts it back with the romaji.
    #[test]
    fn kind_key_after_a_held_slash_converts_only_what_follows_it() {
        unsafe {
            let ctx = sekka_context_new();
            for ch in "a/ka".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            assert_eq!(take_output(ctx), Some("a".to_string()));
            assert_eq!(
                sekka_context_process_key_event(ctx, b'i' as u32, MOD_CTRL, 0),
                1
            );
            assert_eq!(preedit_string(ctx), "カ");
            assert_eq!(sekka_context_process_key_event(ctx, 0xFF08, 0, 0), 1);
            assert_eq!(preedit_string(ctx), "/k");
            sekka_context_free(ctx);
        }
    }

    /// The kind keys with nothing typed and nothing staged keep D-03: they are
    /// not consumed.
    #[test]
    fn kind_keys_with_nothing_typed_are_unconsumed() {
        unsafe {
            for keysym in [
                b'u' as u32,
                b'i' as u32,
                b'k' as u32,
                b'l' as u32,
                b'e' as u32,
            ] {
                let ctx = sekka_context_new();
                let consumed = sekka_context_process_key_event(ctx, keysym, MOD_CTRL, 0);
                assert_eq!(consumed, 0, "keysym={:#x}", keysym);
                sekka_context_free(ctx);
            }
        }
    }

    /// M008 (SC2): Space in the candidate window is no longer "next
    /// candidate": it confirms the selected candidate and is appended to it,
    /// in one CommitString, not forwarded, and the window closes.
    #[test]
    fn space_in_selection_mode_confirms_the_selected_candidate_with_a_space() {
        unsafe {
            let ctx = sekka_context_new();
            reselection_is_entered_for_ka_without_a_dictionary(ctx);
            sekka_context_select_candidate(ctx, 1); // カ (a click)

            let consumed = sekka_context_process_key_event(ctx, 0x20, 0, 0);
            assert_eq!(consumed, 1);
            assert_eq!(take_output(ctx), Some("カ ".to_string()));
            assert_eq!(take_output(ctx), None);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);
            assert_eq!(preedit_string(ctx), "");
            sekka_context_free(ctx);
        }
    }

    /// M008 (SC2): `q` in the candidate window is no longer "cancel": it
    /// confirms the selected candidate and becomes the first romaji
    /// character of the next input.
    #[test]
    fn q_in_selection_mode_confirms_the_selected_candidate_and_starts_new_romaji() {
        unsafe {
            let ctx = sekka_context_new();
            reselection_is_entered_for_ka_without_a_dictionary(ctx);
            sekka_context_select_candidate(ctx, 1); // カ (a click)

            let consumed = sekka_context_process_key_event(ctx, b'q' as u32, 0, 0);
            assert_eq!(consumed, 1);
            assert_eq!(take_output(ctx), Some("カ".to_string()));
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);
            assert_eq!(preedit_string(ctx), "q");
            sekka_context_free(ctx);
        }
    }

    /// M008 (SC6): inside registration, Ctrl-U/I/K in the innermost step's
    /// commit display state switch that step's staged candidate, the window
    /// stays closed and the word being assembled is unchanged; the next key
    /// puts the switched word into the word at the cursor.
    #[test]
    fn staged_switch_inside_registration_switches_the_innermost_step() {
        unsafe {
            let ctx = make_commit_display_state();
            assert_eq!(
                sekka_context_process_key_event(ctx, b'r' as u32, MOD_CTRL, 0),
                1
            );
            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);
            sekka_context_trigger(ctx);
            assert_eq!(preedit_string(ctx), "き");

            for (keysym, expected) in [
                (b'k' as u32, "キ"),
                (b'u' as u32, "き"),
                (b'i' as u32, "キ"),
            ] {
                let consumed = sekka_context_process_key_event(ctx, keysym, MOD_CTRL, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);
                assert_eq!(take_output(ctx), None, "keysym={:#x}", keysym);
                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    0,
                    "keysym={:#x}",
                    keysym
                );
                assert_eq!(sekka_context_is_registering(ctx), 1, "keysym={:#x}", keysym);
                assert_eq!(
                    sekka_context_get_candidate_count(ctx),
                    0,
                    "keysym={:#x}",
                    keysym
                );
                assert_eq!(preedit_string(ctx), expected, "keysym={:#x}", keysym);
                assert!((&*ctx).ctx.active().has_staged_candidate());
            }

            // The next key moves the switched word into the word being assembled.
            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            assert_eq!(preedit_string(ctx), "キK");
            assert_eq!(take_output(ctx), None);

            sekka_context_free(ctx);
        }
    }

    /// M008 (N9): inside registration with nothing staged and no romaji in the
    /// innermost step, the kind keys keep D-177 (consumed, change nothing at
    /// all).
    #[test]
    fn kind_keys_inside_registration_with_nothing_staged_do_nothing() {
        unsafe {
            let ctx = make_commit_display_state();
            assert_eq!(
                sekka_context_process_key_event(ctx, b'r' as u32, MOD_CTRL, 0),
                1
            );
            let before = preedit_string(ctx);

            for keysym in [
                b'u' as u32,
                b'i' as u32,
                b'k' as u32,
                b'l' as u32,
                b'e' as u32,
            ] {
                let consumed = sekka_context_process_key_event(ctx, keysym, MOD_CTRL, 0);
                assert_eq!(consumed, 1, "keysym={:#x}", keysym);
                assert_eq!(take_output(ctx), None, "keysym={:#x}", keysym);
                assert_eq!(
                    sekka_context_take_forward_key(ctx),
                    0,
                    "keysym={:#x}",
                    keysym
                );
                assert_eq!(sekka_context_is_registering(ctx), 1, "keysym={:#x}", keysym);
                assert_eq!(preedit_string(ctx), before, "keysym={:#x}", keysym);
            }

            sekka_context_free(ctx);
        }
    }

    /// Inside registration, a kind key on the innermost step's romaji converts
    /// it straight to that kind in that step (staged, window closed, the word
    /// being assembled unchanged); the next key puts it into the word.
    #[test]
    fn kind_key_on_romaji_inside_registration_converts_the_innermost_step() {
        unsafe {
            let ctx = make_commit_display_state();
            assert_eq!(
                sekka_context_process_key_event(ctx, b'r' as u32, MOD_CTRL, 0),
                1
            );
            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);
            assert_eq!(
                sekka_context_process_key_event(ctx, b'k' as u32, MOD_CTRL, 0),
                1
            );
            assert_eq!(take_output(ctx), None);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);
            assert_eq!(preedit_string(ctx), "キ");
            assert!((&*ctx).ctx.active().has_staged_candidate());

            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            assert_eq!(preedit_string(ctx), "キK");
            assert_eq!(take_output(ctx), None);
            sekka_context_free(ctx);
        }
    }

    /// M008 (E9): in nested registration only the innermost step's staged
    /// candidate switches; the outer steps' frozen candidates are untouched.
    #[test]
    fn staged_switch_in_nested_registration_switches_only_the_innermost_step() {
        unsafe {
            let ctx = make_commit_display_state();
            assert_eq!(
                sekka_context_process_key_event(ctx, b'r' as u32, MOD_CTRL, 0),
                1
            );
            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'i' as u32, 0, 0);
            sekka_context_trigger(ctx); // the middle step stages き
            assert_eq!(
                sekka_context_process_key_event(ctx, b'r' as u32, MOD_CTRL, 0),
                1
            );
            sekka_context_process_key_event(ctx, b'S' as u32, 0, 0);
            sekka_context_process_key_event(ctx, b'a' as u32, 0, 0);
            sekka_context_trigger(ctx); // the innermost step stages さ
            assert_eq!(preedit_string(ctx), "さ");

            assert_eq!(
                sekka_context_process_key_event(ctx, b'k' as u32, MOD_CTRL, 0),
                1
            );
            assert_eq!(preedit_string(ctx), "サ");
            assert_eq!(take_output(ctx), None);
            let nested_prompt = reg_prompt_string(ctx);

            // Cancelling the innermost step returns to the middle step, whose
            // staged candidate is still き.
            assert_eq!(sekka_context_process_key_event(ctx, 0xFF1B, 0, 0), 1);
            assert_eq!(preedit_string(ctx), "き");
            assert_ne!(reg_prompt_string(ctx), nested_prompt);
            assert_eq!(reg_reading_string(ctx), "か");
            assert_eq!(sekka_context_is_registering(ctx), 1);

            sekka_context_free(ctx);
        }
    }

    // === M010: SandS and sticky shift through the C ABI ===

    const SPACE: u32 = 0x20;
    const SEMI: u32 = b';' as u32;
    const BACKSPACE: u32 = 0xFF08;
    const RETURN: u32 = 0xFF0D;
    const SHIFT: u32 = 0x1;

    /// One key event for `run_events`
    #[derive(Clone, Copy)]
    enum Ev {
        /// A key press (keysym, modifiers)
        P(u32, u32),
        /// A key release
        R(u32),
        /// The conversion trigger (`sekka_context_trigger`)
        T,
        /// `sekka_context_reset`
        Reset,
    }

    /// What a sequence of events produced: every return value, every
    /// forward flag, all committed output and the final preedit
    #[derive(Debug, PartialEq)]
    struct Outcome {
        consumed: Vec<c_int>,
        forwarded: Vec<c_int>,
        output: String,
        preedit: String,
        cursor: c_int,
    }

    /// Presses each character of `word` in turn
    fn word_events(word: &str) -> Vec<Ev> {
        word.chars().map(|c| Ev::P(c as u32, 0)).collect()
    }

    unsafe fn run_events(ctx: *mut SekkaContextFfi, events: &[Ev]) -> Outcome {
        unsafe {
            let mut consumed = Vec::new();
            let mut forwarded = Vec::new();
            let mut output = String::new();
            for ev in events {
                let r = match *ev {
                    Ev::P(k, m) => sekka_context_process_key_event(ctx, k, m, 0),
                    Ev::R(k) => sekka_context_process_key_event(ctx, k, 0, 1),
                    Ev::T => sekka_context_trigger(ctx),
                    Ev::Reset => {
                        sekka_context_reset(ctx);
                        -1
                    }
                };
                consumed.push(r);
                forwarded.push(sekka_context_take_forward_key(ctx));
                while let Some(out) = take_output(ctx) {
                    output.push_str(&out);
                }
            }
            Outcome {
                consumed,
                forwarded,
                output,
                preedit: preedit_string(ctx),
                cursor: sekka_context_get_preedit_cursor_pos(ctx),
            }
        }
    }

    /// Runs `events` on a fresh context (no dictionary) with the given options
    unsafe fn run_with(options: (c_int, u32, c_int), events: &[Ev]) -> Outcome {
        unsafe {
            let ctx = sekka_context_new();
            assert_eq!(
                sekka_context_set_key_options(ctx, options.0, options.1, options.2),
                1
            );
            let outcome = run_events(ctx, events);
            sekka_context_free(ctx);
            outcome
        }
    }

    /// Runs `events` on a fresh context with a dictionary holding かんじ -> 漢字
    unsafe fn run_with_kanji_dict(options: (c_int, u32, c_int), events: &[Ev]) -> Outcome {
        unsafe {
            let handles = context_with_real_dicts(&[(
                "かんじ",
                vec![DictEntry::new("漢字"), DictEntry::new("幹事")],
            )]);
            let ctx = handles.ctx;
            assert_eq!(
                sekka_context_set_key_options(ctx, options.0, options.1, options.2),
                1
            );
            let outcome = run_events(ctx, events);
            sekka_free_dictionary(handles.master_dict);
            sekka_free_dictionary(handles.user_dict);
            sekka_context_free(ctx);
            outcome
        }
    }

    const OFF: (c_int, u32, c_int) = (0, 0, 0);
    const SANDS: (c_int, u32, c_int) = (1, 0, 0);
    const SANDS_TRIGGER: (c_int, u32, c_int) = (1, 0, 1);
    const STICKY: (c_int, u32, c_int) = (0, SEMI, 0);
    const BOTH: (c_int, u32, c_int) = (1, SEMI, 0);

    #[test]
    fn set_key_options_accepts_and_rejects_values() {
        unsafe {
            assert_eq!(
                sekka_context_set_key_options(ptr::null_mut(), 1, SEMI, 1),
                0
            );
            let ctx = sekka_context_new();
            assert_eq!(sekka_context_set_key_options(ctx, 1, SEMI, 1), 1);
            assert_eq!(sekka_context_set_key_options(ctx, 0, 0, 0), 1);
            assert_eq!(sekka_context_set_key_options(ctx, 0, b'/' as u32, 0), 1);
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn rejected_sticky_keys_disable_sticky_shift_but_keep_sands() {
        // E13
        unsafe {
            for bad in [b'a' as u32, b'1' as u32, SPACE] {
                let ctx = sekka_context_new();
                assert_eq!(sekka_context_set_key_options(ctx, 1, bad, 0), 0);
                // Sticky shift is off: the rejected key is typed as usual.
                let plain = run_events(ctx, &[Ev::P(b';' as u32, 0), Ev::P(b'k' as u32, 0)]);
                assert_eq!(plain.preedit, ";k");
                // SandS still applies.
                let shifted =
                    run_events(ctx, &[Ev::P(SPACE, 0), Ev::P(b'a' as u32, 0), Ev::R(SPACE)]);
                assert_eq!(shifted.preedit, ";kA");
                sekka_context_free(ctx);
            }
        }
    }

    #[test]
    fn with_both_disabled_releases_return_zero_and_change_nothing() {
        // SC4
        unsafe {
            let base = word_events("ka");
            let mut with_releases = Vec::new();
            for ev in &base {
                with_releases.push(*ev);
                if let Ev::P(k, _) = ev {
                    with_releases.push(Ev::R(*k));
                }
            }
            with_releases.push(Ev::R(SPACE));
            with_releases.push(Ev::R(SEMI));
            let a = run_with(OFF, &base);
            let b = run_with(OFF, &with_releases);
            assert_eq!(a.preedit, b.preedit);
            assert_eq!(a.output, b.output);
            for (i, ev) in with_releases.iter().enumerate() {
                if let Ev::R(_) = ev {
                    assert_eq!(b.consumed[i], 0);
                    assert_eq!(b.forwarded[i], 0);
                }
            }
            // A held Space repeats as before and `;` is an ordinary romaji character.
            let held = [
                Ev::P(b'k' as u32, 0),
                Ev::P(SPACE, 0),
                Ev::P(SPACE, 0),
                Ev::P(SEMI, 0),
            ];
            let held_out = run_with(OFF, &held);
            assert_eq!(held_out.output, "k ");
            assert_eq!(held_out.consumed, vec![1, 1, 0, 1]);
            assert_eq!(held_out.preedit, ";");
        }
    }

    #[test]
    fn sands_space_held_over_k_gives_the_same_conversion_as_kanji() {
        // SC1
        unsafe {
            let mut events = vec![Ev::P(SPACE, 0), Ev::P(b'k' as u32, 0), Ev::R(SPACE)];
            events.extend(word_events("anji"));
            events.push(Ev::T);
            let sands = run_with_kanji_dict(SANDS, &events);

            let mut reference = word_events("Kanji");
            reference.push(Ev::T);
            let plain = run_with_kanji_dict(OFF, &reference);

            assert_eq!(sands.preedit, plain.preedit);
            assert_eq!(sands.preedit, "漢字");
            assert_eq!(sands.output, plain.output);
        }
    }

    #[test]
    fn sands_space_tap_gives_one_space_even_with_auto_repeat() {
        // SC2
        unsafe {
            let plain = run_with(OFF, &[Ev::P(b'k' as u32, 0), Ev::P(SPACE, 0)]);
            for repeats in [0, 1, 5] {
                let mut events = vec![Ev::P(b'k' as u32, 0), Ev::P(SPACE, 0)];
                for _ in 0..repeats {
                    events.push(Ev::P(SPACE, 0));
                }
                events.push(Ev::R(SPACE));
                let sands = run_with(SANDS, &events);
                assert_eq!(sands.output, plain.output);
                assert_eq!(sands.output, "k ");
                assert_eq!(sands.preedit, plain.preedit);
                assert_eq!(*sands.consumed.last().unwrap(), 1);
                assert_eq!(*sands.forwarded.last().unwrap(), 0);
            }
            // With nothing to commit the Space is forwarded on release, as the plain
            // Space would have reached the application.
            let empty = run_with(SANDS, &[Ev::P(SPACE, 0), Ev::P(SPACE, 0), Ev::R(SPACE)]);
            assert_eq!(empty.consumed, vec![1, 1, 1]);
            assert_eq!(empty.forwarded, vec![0, 0, 1]);
            assert_eq!(empty.output, "");
        }
    }

    #[test]
    fn sticky_semicolon_before_k_gives_the_same_conversion_as_kanji() {
        // SC3
        unsafe {
            let mut events = vec![Ev::P(SEMI, 0)];
            events.extend(word_events("kanji"));
            events.push(Ev::T);
            let sticky = run_with_kanji_dict(STICKY, &events);

            let mut reference = word_events("Kanji");
            reference.push(Ev::T);
            let plain = run_with_kanji_dict(OFF, &reference);

            assert_eq!(sticky.preedit, plain.preedit);
            assert_eq!(sticky.preedit, "漢字");

            let twice = run_with(STICKY, &[Ev::P(SEMI, 0), Ev::P(SEMI, 0)]);
            let once = run_with(OFF, &[Ev::P(SEMI, 0)]);
            assert_eq!(twice.preedit, once.preedit);
            assert_eq!(twice.preedit, ";");
            assert_eq!(twice.output, "");
        }
    }

    #[test]
    fn sands_non_letter_keys_are_unshifted_and_the_space_is_not_typed() {
        // E1
        unsafe {
            let sands = run_with(
                SANDS,
                &[
                    Ev::P(b'k' as u32, 0),
                    Ev::P(SPACE, 0),
                    Ev::P(b'1' as u32, 0),
                    Ev::P(RETURN, 0),
                    Ev::R(SPACE),
                ],
            );
            let plain = run_with(
                OFF,
                &[
                    Ev::P(b'k' as u32, 0),
                    Ev::P(b'1' as u32, 0),
                    Ev::P(RETURN, 0),
                ],
            );
            assert_eq!(sands.output, plain.output);
            assert_eq!(sands.output, "k1");
            assert_eq!(sands.forwarded[3], 1);
            assert_eq!(*sands.consumed.last().unwrap(), 1);
            assert_eq!(*sands.forwarded.last().unwrap(), 0);

            // The trigger also uses the held Space.
            let trig = run_with(
                SANDS,
                &[Ev::P(b'k' as u32, 0), Ev::P(SPACE, 0), Ev::T, Ev::R(SPACE)],
            );
            let trig_plain = run_with(OFF, &[Ev::P(b'k' as u32, 0), Ev::T]);
            assert_eq!(trig.preedit, trig_plain.preedit);
            assert_eq!(trig.output, trig_plain.output);
        }
    }

    #[test]
    fn sands_overlapping_presses_give_a_then_uppercase_b() {
        // E2
        unsafe {
            let out = run_with(
                SANDS,
                &[
                    Ev::P(b'a' as u32, 0),
                    Ev::R(b'a' as u32),
                    Ev::P(SPACE, 0),
                    Ev::P(b'b' as u32, 0),
                    Ev::R(SPACE),
                    Ev::R(b'b' as u32),
                ],
            );
            assert_eq!(out.preedit, "aB");
            assert_eq!(out.output, "");
        }
    }

    #[test]
    fn sands_in_the_candidate_window_acts_like_shift_letter_or_space() {
        // E3
        unsafe {
            let mut open = word_events("Kanji");
            open.push(Ev::T);
            open.push(Ev::T);

            let mut shifted = open.clone();
            shifted.extend([Ev::P(SPACE, 0), Ev::P(b'k' as u32, 0), Ev::R(SPACE)]);
            let mut shifted_ref = open.clone();
            shifted_ref.push(Ev::P(b'K' as u32, 0));
            let a = run_with_kanji_dict(SANDS, &shifted);
            let b = run_with_kanji_dict(OFF, &shifted_ref);
            assert_eq!(a.preedit, b.preedit);
            assert_eq!(a.output, b.output);

            let mut tapped = open.clone();
            tapped.extend([Ev::P(SPACE, 0), Ev::R(SPACE)]);
            let mut tapped_ref = open.clone();
            tapped_ref.push(Ev::P(SPACE, 0));
            let a = run_with_kanji_dict(SANDS, &tapped);
            let b = run_with_kanji_dict(OFF, &tapped_ref);
            assert_eq!(a.preedit, b.preedit);
            assert_eq!(a.output, b.output);
            assert!(a.output.ends_with(' '));
        }
    }

    #[test]
    fn sands_tap_is_the_trigger_when_space_is_a_trigger_key() {
        // E4
        unsafe {
            let mut events = word_events("Kanji");
            events.extend([Ev::P(SPACE, 0), Ev::R(SPACE)]);
            let mut reference = word_events("Kanji");
            reference.push(Ev::T);
            let a = run_with_kanji_dict(SANDS_TRIGGER, &events);
            let b = run_with_kanji_dict(OFF, &reference);
            assert_eq!(a.preedit, "漢字");
            assert_eq!(a.preedit, b.preedit);

            // Letters typed while it is held are still shifted.
            let held = run_with(
                SANDS_TRIGGER,
                &[Ev::P(SPACE, 0), Ev::P(b'k' as u32, 0), Ev::R(SPACE)],
            );
            assert_eq!(held.preedit, "K");

            // A tap with nothing to convert forwards the Space press.
            let empty = run_with(SANDS_TRIGGER, &[Ev::P(SPACE, 0), Ev::R(SPACE)]);
            assert_eq!(empty.forwarded, vec![0, 1]);
        }
    }

    #[test]
    fn reset_drops_the_held_space() {
        // E5
        unsafe {
            let out = run_with(
                SANDS,
                &[
                    Ev::P(b'k' as u32, 0),
                    Ev::P(SPACE, 0),
                    Ev::Reset,
                    Ev::R(SPACE),
                ],
            );
            assert_eq!(*out.consumed.last().unwrap(), 0);
            assert_eq!(*out.forwarded.last().unwrap(), 0);
            assert_eq!(out.output, "");
            assert_eq!(out.preedit, "");
        }
    }

    #[test]
    fn a_space_release_without_its_press_is_passed_through() {
        // E6
        unsafe {
            let out = run_with(BOTH, &[Ev::R(SPACE), Ev::P(b'k' as u32, 0), Ev::R(SPACE)]);
            assert_eq!(out.consumed, vec![0, 1, 0]);
            assert_eq!(out.preedit, "k");
        }
    }

    #[test]
    fn a_space_with_a_real_modifier_is_not_sands() {
        // E7
        unsafe {
            for m in [SHIFT, MOD_CTRL, MOD_ALT, MOD_SUPER] {
                let sands = run_with(
                    SANDS,
                    &[Ev::P(b'k' as u32, 0), Ev::P(SPACE, m), Ev::R(SPACE)],
                );
                let plain = run_with(OFF, &[Ev::P(b'k' as u32, 0), Ev::P(SPACE, m & !SHIFT)]);
                assert_eq!(sands.output, plain.output);
                assert_eq!(sands.preedit, plain.preedit);
                assert_eq!(sands.consumed[1], plain.consumed[1]);
                assert_eq!(sands.forwarded[1], plain.forwarded[1]);
                assert_eq!(*sands.consumed.last().unwrap(), 0);
            }
        }
    }

    #[test]
    fn sticky_then_a_digit_or_symbol_types_both() {
        // E8
        unsafe {
            for key in [b'1' as u32, b'(' as u32, b'-' as u32] {
                let sticky = run_with(
                    STICKY,
                    &[Ev::P(b'k' as u32, 0), Ev::P(SEMI, 0), Ev::P(key, 0)],
                );
                let plain = run_with(OFF, &[Ev::P(b'k' as u32, 0), Ev::P(SEMI, 0), Ev::P(key, 0)]);
                assert_eq!(sticky.output, plain.output);
                assert_eq!(sticky.preedit, plain.preedit);
            }
            // With an empty buffer too.
            let sticky = run_with(STICKY, &[Ev::P(SEMI, 0), Ev::P(b'(' as u32, 0)]);
            let plain = run_with(OFF, &[Ev::P(SEMI, 0), Ev::P(b'(' as u32, 0)]);
            assert_eq!(sticky.output, plain.output);
            assert_eq!(sticky.output, ";(");
        }
    }

    #[test]
    fn sticky_then_backspace_only_cancels() {
        // E9
        unsafe {
            let out = run_with(
                STICKY,
                &[
                    Ev::P(b'k' as u32, 0),
                    Ev::P(b'a' as u32, 0),
                    Ev::P(SEMI, 0),
                    Ev::P(BACKSPACE, 0),
                ],
            );
            assert_eq!(out.preedit, "ka");
            assert_eq!(out.output, "");
            assert_eq!(out.consumed[3], 1);
            assert_eq!(out.forwarded[3], 0);
        }
    }

    #[test]
    fn sticky_then_a_non_character_key_types_the_key_first() {
        // E10
        unsafe {
            for key in [RETURN, 0xFF1B] {
                let sticky = run_with(
                    STICKY,
                    &[Ev::P(b'k' as u32, 0), Ev::P(SEMI, 0), Ev::P(key, 0)],
                );
                let plain = run_with(OFF, &[Ev::P(b'k' as u32, 0), Ev::P(SEMI, 0), Ev::P(key, 0)]);
                assert_eq!(
                    sticky,
                    Outcome {
                        consumed: vec![1, 1, plain.consumed[2]],
                        forwarded: plain.forwarded.clone(),
                        ..plain
                    }
                );
            }
            // Empty buffer: `;` is committed and Enter is forwarded.
            let out = run_with(STICKY, &[Ev::P(SEMI, 0), Ev::P(RETURN, 0)]);
            assert_eq!(out.output, ";");
            assert_eq!(out.consumed, vec![1, 1]);
            assert_eq!(out.forwarded, vec![0, 1]);
            // The trigger converts with the key typed.
            let mut events = vec![Ev::P(SEMI, 0)];
            events.extend(word_events("kanji"));
            events.push(Ev::P(SEMI, 0));
            events.push(Ev::T);
            let mut reference = word_events("Kanji;");
            reference.push(Ev::T);
            let a = run_with(STICKY, &events);
            let b = run_with(OFF, &reference);
            assert_eq!(a.preedit, b.preedit);
            assert_eq!(a.output, b.output);
        }
    }

    #[test]
    fn a_pending_sticky_key_is_shown_at_the_cursor() {
        // E11
        unsafe {
            let ctx = sekka_context_new();
            sekka_context_set_key_options(ctx, 0, SEMI, 0);
            let out = run_events(ctx, &word_events("ka"));
            assert_eq!(out.preedit, "ka");
            let out = run_events(ctx, &[Ev::P(SEMI, 0)]);
            assert_eq!(out.preedit, "ka;");
            assert_eq!(out.cursor, 3);
            let out = run_events(ctx, &[Ev::P(b'k' as u32, 0)]);
            assert_eq!(out.preedit, "kaK");
            assert_eq!(out.cursor, 3);
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn reset_drops_the_pending_sticky_key() {
        // E12
        unsafe {
            let out = run_with(STICKY, &[Ev::P(SEMI, 0), Ev::Reset, Ev::P(b'k' as u32, 0)]);
            assert_eq!(out.output, "");
            assert_eq!(out.preedit, "k");
        }
    }

    #[test]
    fn sticky_and_sands_together_shift_once() {
        // E14
        unsafe {
            let out = run_with(
                BOTH,
                &[
                    Ev::P(SEMI, 0),
                    Ev::P(SPACE, 0),
                    Ev::P(b'k' as u32, 0),
                    Ev::R(SPACE),
                    Ev::P(b'a' as u32, 0),
                ],
            );
            assert_eq!(out.preedit, "Ka");
            assert_eq!(out.output, "");
        }
    }

    #[test]
    fn set_key_options_drops_the_held_space_and_the_pending_sticky_key() {
        // E15
        unsafe {
            let ctx = sekka_context_new();
            sekka_context_set_key_options(ctx, 1, SEMI, 0);
            run_events(
                ctx,
                &[Ev::P(b'k' as u32, 0), Ev::P(SEMI, 0), Ev::P(SPACE, 0)],
            );
            assert_eq!(preedit_string(ctx), "k;");
            assert_eq!(sekka_context_set_key_options(ctx, 1, SEMI, 0), 1);
            assert_eq!(preedit_string(ctx), "k");
            let out = run_events(ctx, &[Ev::R(SPACE), Ev::P(b'a' as u32, 0)]);
            assert_eq!(out.consumed, vec![0, 1]);
            assert_eq!(out.output, "");
            assert_eq!(out.preedit, "ka");
            sekka_context_free(ctx);
        }
    }

    // === M012: narrowing the candidates with a hint through the C ABI ===

    const CTRL: u32 = 0x4;
    const ESCAPE: u32 = 0xFF1B;
    const PLUS: u32 = b'+' as u32;

    /// The small dictionary shaped like SKK-JISYO.L for the hint tests
    fn hint_dict_entries() -> Vec<(&'static str, Vec<DictEntry>)> {
        let words = |list: &[&str]| list.iter().map(|w| DictEntry::new(*w)).collect();
        vec![
            (
                "かんどう",
                words(&["感動", "勘当", "完動", "間道", "官道", "貫道"]),
            ),
            (
                "あいだ",
                words(&["間", "相田", "愛田", "藍田", "会田", "合田", "英田"]),
            ),
            ("わ", words(&["和", "輪", "環", "話", "羽"])),
            ("へいわ", words(&["平和"])),
            ("かんあつ", words(&["感圧", "缶圧"])),
            ("かんじ", words(&["漢字", "幹事"])),
            ("にほんご", words(&["日本語"])),
        ]
    }

    /// A context on the hint dictionary with the given hint key and key options
    ///
    /// `hint_first` decides which of the two setters is called first.
    unsafe fn hint_context(
        hint: u32,
        options: (c_int, u32, c_int),
        hint_first: bool,
    ) -> RealDictHandles {
        unsafe {
            let handles = context_with_real_dicts(&hint_dict_entries());
            let ctx = handles.ctx;
            if hint_first {
                assert_eq!(sekka_context_set_hint_key(ctx, hint), 1);
            }
            assert_eq!(
                sekka_context_set_key_options(ctx, options.0, options.1, options.2),
                1
            );
            if !hint_first {
                assert_eq!(sekka_context_set_hint_key(ctx, hint), 1);
            }
            handles
        }
    }

    unsafe fn free_handles(handles: RealDictHandles) {
        unsafe {
            sekka_context_free(handles.ctx);
            sekka_free_dictionary(handles.master_dict);
            sekka_free_dictionary(handles.user_dict);
        }
    }

    /// Every candidate of the open candidate window
    unsafe fn window_candidates(ctx: *mut SekkaContextFfi) -> Vec<String> {
        unsafe {
            let total = sekka_context_get_candidate_count(ctx);
            let mut buf: Vec<*mut c_char> = vec![ptr::null_mut(); total.max(1) as usize];
            let count = sekka_context_get_candidates(ctx, buf.as_mut_ptr(), total.max(1), 0);
            let list = buf[..count as usize]
                .iter()
                .map(|&p| CStr::from_ptr(p).to_str().unwrap().to_string())
                .collect();
            sekka_free_candidate_list(buf.as_mut_ptr(), count);
            list
        }
    }

    /// What one conversion shows: the staged first candidate, the whole
    /// candidate window of the reselection and what Enter commits
    #[derive(Debug, PartialEq)]
    struct Converted {
        staged: String,
        candidates: Vec<String>,
        committed: String,
    }

    /// Types `word` (each key must be consumed), converts it, opens the
    /// reselection, commits the first candidate and resets the context
    unsafe fn convert_word(ctx: *mut SekkaContextFfi, word: &str) -> Converted {
        unsafe {
            for ch in word.chars() {
                assert_eq!(sekka_context_process_key_event(ctx, ch as u32, 0, 0), 1);
            }
            sekka_context_trigger(ctx);
            let staged = preedit_string(ctx);
            sekka_context_trigger(ctx);
            let candidates = window_candidates(ctx);
            sekka_context_process_key_event(ctx, ESCAPE, 0, 0);
            sekka_context_process_key_event(ctx, RETURN, 0, 0);
            sekka_context_take_forward_key(ctx);
            let mut committed = String::new();
            while let Some(out) = take_output(ctx) {
                committed.push_str(&out);
            }
            sekka_context_reset(ctx);
            Converted {
                staged,
                candidates,
                committed,
            }
        }
    }

    /// The candidates without the two alphabet candidates (the last two)
    fn without_alphabet(candidates: &[String]) -> Vec<String> {
        candidates[..candidates.len() - 2].to_vec()
    }

    #[test]
    fn set_hint_key_accepts_and_rejects_values() {
        // SC5, E12
        unsafe {
            assert_eq!(sekka_context_set_hint_key(ptr::null_mut(), SEMI), 0);
            assert_eq!(sekka_context_set_hint_key(ptr::null_mut(), 0), 0);
            let ctx = sekka_context_new();
            assert_eq!(sekka_context_set_hint_key(ctx, SEMI), 1);
            assert_eq!(sekka_context_set_hint_key(ctx, PLUS), 1);
            assert_eq!(sekka_context_set_hint_key(ctx, 0), 1);
            for bad in [
                b'a' as u32,
                b'A' as u32,
                b'1' as u32,
                SPACE,
                b'-' as u32,
                b'/' as u32,
                b'>' as u32,
                0x7F,
                0x20AC,
            ] {
                assert_eq!(sekka_context_set_hint_key(ctx, SEMI), 1);
                assert_eq!(sekka_context_set_hint_key(ctx, bad), 0, "{:#x}", bad);
                assert_eq!((*ctx).ctx.hint_key(), None, "{:#x}", bad);
            }
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn set_hint_key_changes_nothing_else() {
        unsafe {
            let ctx = sekka_context_new();
            sekka_context_set_key_options(ctx, 1, SEMI, 0);
            run_events(ctx, &[Ev::P(b'k' as u32, 0), Ev::P(SEMI, 0)]);
            assert_eq!(preedit_string(ctx), "k;");
            assert_eq!(sekka_context_set_hint_key(ctx, PLUS), 1);
            assert_eq!(preedit_string(ctx), "k;");
            let out = run_events(ctx, &[Ev::P(b'a' as u32, 0)]);
            assert_eq!(out.preedit, "kA");
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_hint_narrows_the_body_candidates_in_their_order() {
        // SC1, E4, E5, E7
        unsafe {
            let handles = hint_context(SEMI, OFF, true);
            let ctx = handles.ctx;
            let body = convert_word(ctx, "Kandou");
            let hinted = convert_word(ctx, "Kandou;aida");
            assert_eq!(hinted.staged, "間道");
            assert_eq!(hinted.candidates, vec!["間道"]);
            let expected: Vec<String> = body
                .candidates
                .iter()
                .filter(|c| c.chars().any(|ch| "間相田愛藍会合英".contains(ch)))
                .cloned()
                .collect();
            assert_eq!(hinted.candidates, expected);
            assert_eq!(hinted.committed, "間道");
            assert_eq!(convert_word(ctx, "Kandou;Aida"), hinted);

            let wa = convert_word(ctx, "Wa;heiwa");
            assert_eq!(wa.staged, "和");
            assert_eq!(wa.candidates, vec!["和"]);
            free_handles(handles);
        }
    }

    #[test]
    fn a_hint_that_keeps_nothing_leaves_the_body_candidates() {
        // SC2, E1, E3, E6, E8, E9
        unsafe {
            let handles = hint_context(SEMI, OFF, true);
            let ctx = handles.ctx;
            let body = convert_word(ctx, "Kandou");
            for typed in [
                "Kandou;heiwa",
                "Kandou;kanji",
                "Kandou;nainai",
                "Kandou;",
                "Kandou;aid",
                "Kandou;ai;da",
            ] {
                // Exactly the list of `Kandou`, alphabet candidates included.
                let got = convert_word(ctx, typed);
                assert_eq!(got, body, "{}", typed);
                assert_eq!(got.candidates.last().unwrap(), "Kandou");
            }
            free_handles(handles);
        }
    }

    #[test]
    fn inputs_outside_the_hint_scope_convert_as_with_hints_off() {
        // SC3, E2, N1
        unsafe {
            let on = hint_context(SEMI, OFF, true);
            let off = hint_context(0, OFF, true);
            for typed in [
                "kandou;aida",
                "OkonaU;aida",
                "kanJi;aida",
                "12;34",
                "K;aida",
            ] {
                assert_eq!(
                    convert_word(on.ctx, typed),
                    convert_word(off.ctx, typed),
                    "{}",
                    typed
                );
            }
            free_handles(on);
            free_handles(off);
        }
    }

    #[test]
    fn a_hint_key_equal_to_the_sticky_key_leaves_it_to_sticky_shift() {
        // SC5, E13, N8
        unsafe {
            for hint_first in [true, false] {
                let both = hint_context(SEMI, STICKY, hint_first);
                let sticky_only = hint_context(0, STICKY, true);
                let ctx = both.ctx;
                let typed = convert_word(ctx, ";kanji");
                assert_eq!(typed.staged, "漢字");
                assert_eq!(typed, convert_word(ctx, "Kanji"));
                let not_narrowed = convert_word(ctx, "Kandou;aida");
                assert_eq!(not_narrowed, convert_word(sticky_only.ctx, "Kandou;aida"));
                assert_ne!(not_narrowed.candidates, vec!["間道"]);
                free_handles(both);
                free_handles(sticky_only);
            }
            // Sticky shift on another key: the hint works again.
            let handles = hint_context(SEMI, (0, b':' as u32, 0), false);
            assert_eq!(
                convert_word(handles.ctx, "Kandou;aida").candidates,
                vec!["間道"]
            );
            free_handles(handles);
        }
    }

    #[test]
    fn the_hint_key_at_ctrl_j_decides() {
        // E14
        unsafe {
            let handles = hint_context(SEMI, OFF, true);
            let ctx = handles.ctx;
            let body = convert_word(ctx, "Kandou");
            for ch in "Kandou;aida".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            assert_eq!(sekka_context_set_hint_key(ctx, 0), 1);
            sekka_context_trigger(ctx);
            sekka_context_trigger(ctx);
            let got = window_candidates(ctx);
            assert_ne!(without_alphabet(&got), vec!["間道"]);
            assert_ne!(got, body.candidates);
            sekka_context_reset(ctx);
            free_handles(handles);
        }
    }

    #[test]
    fn the_live_guide_needs_no_trigger_and_holds_a_waiting_consonant() {
        unsafe {
            let ctx = sekka_context_new();
            for ch in "nihongo".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            let live = sekka_context_get_live_guide(ctx);
            assert_eq!(CStr::from_ptr(live).to_str().unwrap(), "[にほんご]");
            sekka_free_string(live);
            assert_eq!(sekka_context_live_guide_change_ms(ctx), 0);
            // The windowed guide is unchanged: no trigger, no guide.
            let windowed = sekka_context_get_guide(ctx);
            assert_eq!(CStr::from_ptr(windowed).to_str().unwrap(), "");
            sekka_free_string(windowed);

            // The "h" waits for its vowel: the guide of `nihongo` stays, the
            // settled guide (only the letters in full width) is empty, and the
            // change comes within the settle time.
            sekka_context_process_key_event(ctx, 'h' as u32, 0, 0);
            let live = sekka_context_get_live_guide(ctx);
            assert_eq!(CStr::from_ptr(live).to_str().unwrap(), "[にほんご]");
            sekka_free_string(live);
            let settled = sekka_context_get_settled_guide(ctx);
            assert_eq!(CStr::from_ptr(settled).to_str().unwrap(), "");
            sekka_free_string(settled);
            let change = sekka_context_live_guide_change_ms(ctx);
            let settle_ms = crate::context::GUIDE_SETTLE.as_millis() as c_int;
            assert!(change > 0 && change <= settle_ms + 1, "change={change}");
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn the_live_guide_functions_accept_null() {
        unsafe {
            assert!(sekka_context_get_live_guide(ptr::null_mut()).is_null());
            assert!(sekka_context_get_settled_guide(ptr::null_mut()).is_null());
            assert_eq!(sekka_context_live_guide_change_ms(ptr::null_mut()), 0);
        }
    }

    #[test]
    fn the_guide_shows_the_narrowed_first_candidate() {
        // SC4
        unsafe {
            let handles = hint_context(SEMI, OFF, true);
            let ctx = handles.ctx;
            // A trigger with nothing typed opens the guide window.
            sekka_context_trigger(ctx);
            for ch in "Kandou;aida".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            assert_eq!(preedit_string(ctx), "Kandou;aida");
            let guide = sekka_context_get_guide(ctx);
            assert_eq!(CStr::from_ptr(guide).to_str().unwrap(), "[間道]");
            sekka_free_string(guide);
            free_handles(handles);
        }
    }

    #[test]
    fn learning_and_registration_use_only_the_body_reading() {
        // SC4, N3
        unsafe {
            let handles = hint_context(SEMI, OFF, true);
            let ctx = handles.ctx;
            let user = &(*handles.user_dict).dict;
            assert_eq!(convert_word(ctx, "Kandou;aida").committed, "間道");
            let learned = user.lookup("かんどう").expect("lookup failed");
            assert_eq!(learned[0].word, "間道", "{:?}", learned);
            for reading in ["あいだ", "かんどうあいだ"] {
                assert!(user.lookup(reading).unwrap().is_empty(), "{}", reading);
            }

            // Ctrl-R during the reselection registers under the body reading.
            for ch in "Kandou;aida".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            sekka_context_trigger(ctx);
            assert_eq!(
                sekka_context_process_key_event(ctx, b'R' as u32, CTRL, 0),
                1
            );
            assert_eq!(reg_reading_string(ctx), "かんどう");
            for ch in "Ai".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_process_key_event(ctx, RETURN, 0, 0);
            assert_eq!(sekka_context_is_registering(ctx), 0);
            assert_eq!(take_output(ctx).as_deref(), Some("Ai"));
            let registered = user.lookup("かんどう").unwrap();
            assert!(
                registered.iter().any(|e| e.word == "Ai"),
                "{:?}",
                registered
            );
            for reading in ["あいだ", "かんどうあいだ"] {
                assert!(user.lookup(reading).unwrap().is_empty(), "{}", reading);
            }
            free_handles(handles);
        }
    }

    #[test]
    fn kind_switches_backspace_and_the_window_keys_with_a_hint() {
        // SC4, E10, E11
        unsafe {
            let handles = hint_context(SEMI, OFF, true);
            let ctx = handles.ctx;
            let type_and_convert = |ctx| {
                for ch in "Kandou;aida".chars() {
                    sekka_context_process_key_event(ctx, ch as u32, 0, 0);
                }
                sekka_context_trigger(ctx);
            };

            // Right after Ctrl-J: Ctrl-U, Ctrl-I and Ctrl-K pick the body's kana.
            type_and_convert(ctx);
            assert_eq!(
                sekka_context_process_key_event(ctx, b'U' as u32, CTRL, 0),
                1
            );
            assert_eq!(preedit_string(ctx), "かんどう");
            assert_eq!(
                sekka_context_process_key_event(ctx, b'K' as u32, CTRL, 0),
                1
            );
            assert_eq!(preedit_string(ctx), "カンドウ");
            sekka_context_reset(ctx);
            type_and_convert(ctx);
            assert_eq!(
                sekka_context_process_key_event(ctx, b'I' as u32, CTRL, 0),
                1
            );
            assert_eq!(preedit_string(ctx), "カンドウ");
            sekka_context_reset(ctx);

            // In the reselection: Ctrl-J, Ctrl-N and Ctrl-P stay in the narrowed
            // list, Esc and Ctrl-G go back to its first candidate.
            type_and_convert(ctx);
            sekka_context_trigger(ctx);
            assert_eq!(window_candidates(ctx), vec!["間道"]);
            sekka_context_trigger(ctx);
            assert_eq!(preedit_string(ctx), "間道");
            sekka_context_process_key_event(ctx, b'N' as u32, CTRL, 0);
            assert_eq!(preedit_string(ctx), "間道");
            sekka_context_process_key_event(ctx, b'P' as u32, CTRL, 0);
            assert_eq!(preedit_string(ctx), "間道");
            sekka_context_process_key_event(ctx, ESCAPE, 0, 0);
            assert_eq!(preedit_string(ctx), "間道");
            sekka_context_trigger(ctx);
            sekka_context_process_key_event(ctx, b'G' as u32, CTRL, 0);
            assert_eq!(preedit_string(ctx), "間道");

            // Ctrl-L, Ctrl-E, Ctrl-U and Ctrl-K in the reselection.
            sekka_context_trigger(ctx);
            assert_eq!(
                sekka_context_process_key_event(ctx, b'L' as u32, CTRL, 0),
                1
            );
            assert_eq!(preedit_string(ctx), "Kandou;aida");
            assert_eq!(
                sekka_context_process_key_event(ctx, b'E' as u32, CTRL, 0),
                1
            );
            assert_eq!(preedit_string(ctx), "Ｋａｎｄｏｕ；ａｉｄａ");
            assert_eq!(
                sekka_context_process_key_event(ctx, b'U' as u32, CTRL, 0),
                1
            );
            assert_eq!(preedit_string(ctx), "かんどう");
            assert_eq!(
                sekka_context_process_key_event(ctx, b'K' as u32, CTRL, 0),
                1
            );
            assert_eq!(preedit_string(ctx), "カンドウ");
            assert_eq!(
                sekka_context_process_key_event(ctx, b'A' as u32, CTRL, 0),
                1
            );
            assert_eq!(preedit_string(ctx), "感動");

            // BackSpace in the reselection reverts to the typed romaji minus one.
            assert_eq!(sekka_context_process_key_event(ctx, BACKSPACE, 0, 0), 1);
            assert_eq!(preedit_string(ctx), "Kandou;aid");
            assert_eq!(sekka_context_is_registering(ctx), 0);
            free_handles(handles);
        }
    }

    #[test]
    fn a_hint_key_outside_the_romaji_characters_is_buffered_only_after_a_body() {
        // SC3, N1
        unsafe {
            let handles = hint_context(PLUS, OFF, true);
            let ctx = handles.ctx;
            assert_eq!(convert_word(ctx, "Kandou+ai+da").staged, "感動");
            let hinted = convert_word(ctx, "Kandou+aida");
            assert_eq!(hinted.candidates, vec!["間道"]);

            // Anywhere else `+` commits with the buffer, as before.
            for prefix in ["kandou", "OkonaU", "12", "K"] {
                for ch in prefix.chars() {
                    sekka_context_process_key_event(ctx, ch as u32, 0, 0);
                }
                assert_eq!(sekka_context_process_key_event(ctx, PLUS, 0, 0), 1);
                assert_eq!(take_output(ctx), Some(format!("{}+", prefix)));
                assert_eq!(preedit_string(ctx), "");
            }
            // With nothing typed it is not consumed.
            assert_eq!(sekka_context_process_key_event(ctx, PLUS, 0, 0), 0);
            free_handles(handles);
        }
    }

    // === M013: paging, selection keys and Enter in the candidate window ===

    const KP_ENTER: u32 = 0xFF8D;

    /// The 12 dictionary words of かんじ (real data, see
    /// `measures_how_learning_changes_the_keystroke_count`)
    fn paging_dict_entries() -> Vec<(&'static str, Vec<DictEntry>)> {
        let words = |list: &[&str]| list.iter().map(|w| DictEntry::new(*w)).collect();
        vec![(
            "かんじ",
            words(&[
                "漢字", "幹事", "監事", "感じ", "寛治", "莞爾", "完爾", "完治", "官寺", "換字",
                "冠辞", "完児",
            ]),
        )]
    }

    /// Opens the candidate window of `Kanji` (Ctrl-J twice) and returns every
    /// candidate in it
    unsafe fn open_kanji_window(ctx: *mut SekkaContextFfi) -> Vec<String> {
        unsafe {
            for ch in "Kanji".chars() {
                assert_eq!(sekka_context_process_key_event(ctx, ch as u32, 0, 0), 1);
            }
            assert_eq!(sekka_context_trigger(ctx), 1);
            assert_eq!(sekka_context_trigger(ctx), 1);
            assert_eq!((&*ctx).ctx.active().state(), ConversionState::Selecting);
            assert_eq!(sekka_context_get_candidate_index(ctx), 0);
            window_candidates(ctx)
        }
    }

    /// The index of the head of every page, in order
    fn page_starts(count: usize, size: usize) -> Vec<i32> {
        (0..count).step_by(size).map(|i| i as i32).collect()
    }

    #[test]
    fn set_selection_keys_accepts_and_rejects_values() {
        // AC1: the default, accepted values, and rejected values keep the previous keys.
        unsafe {
            assert_eq!(
                sekka_context_set_selection_keys(ptr::null_mut(), c"asdfjkl".as_ptr()),
                0
            );
            let ctx = sekka_context_new();
            assert_eq!(
                (&*ctx).ctx.selection_keys(),
                &['a', 's', 'd', 'f', 'j', 'k', 'l']
            );
            assert_eq!(sekka_context_set_selection_keys(ctx, ptr::null()), 0);
            assert_eq!(
                sekka_context_set_selection_keys(ctx, c"1234567890".as_ptr()),
                1
            );
            for rejected in [
                c"",
                c"abcdefghijk",
                c"Asdf",
                c"as;d",
                c"asda",
                c"12345678901",
            ] {
                assert_eq!(
                    sekka_context_set_selection_keys(ctx, rejected.as_ptr()),
                    0,
                    "{:?}",
                    rejected
                );
                assert_eq!((&*ctx).ctx.selection_keys().len(), 10, "{:?}", rejected);
                assert_eq!((&*ctx).ctx.selection_keys()[0], '1', "{:?}", rejected);
            }
            assert_eq!(
                sekka_context_set_selection_keys(ctx, c"asdfjkl".as_ptr()),
                1
            );
            assert_eq!((&*ctx).ctx.selection_keys().len(), 7);

            // Nothing else changes: the romaji typed so far stays.
            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            assert_eq!(sekka_context_set_selection_keys(ctx, c"as".as_ptr()), 1);
            assert_eq!(preedit_string(ctx), "K");
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn the_next_and_previous_page_keys_move_to_the_head_of_a_page() {
        // AC2 (SC3, E1, N9): the trigger, Ctrl-J and Ctrl-N go to the head of the next
        // page, Ctrl-P to the head of the previous page, wrapping at the ends, without
        // committing or forwarding anything.
        unsafe {
            for (keys, size) in [(c"asdfjkl", 7usize), (c"1234567890", 10usize)] {
                let handles = context_with_real_dicts(&paging_dict_entries());
                let ctx = handles.ctx;
                assert_eq!(sekka_context_set_selection_keys(ctx, keys.as_ptr()), 1);
                let candidates = open_kanji_window(ctx);
                assert!(candidates.len() > 10, "{:?}", candidates);
                let starts = page_starts(candidates.len(), size);
                assert!(starts.len() >= 2, "{:?}", starts);

                let next_keys: [&dyn Fn() -> c_int; 3] = [
                    &|| sekka_context_trigger(ctx),
                    &|| sekka_context_process_key_event(ctx, b'J' as u32, CTRL, 0),
                    &|| sekka_context_process_key_event(ctx, b'N' as u32, CTRL, 0),
                ];
                for next in next_keys {
                    for step in 1..=starts.len() {
                        assert_eq!(next(), 1);
                        let expected = starts[step % starts.len()];
                        assert_eq!(sekka_context_get_candidate_index(ctx), expected);
                        assert_eq!(preedit_string(ctx), candidates[expected as usize]);
                        assert_eq!(take_output(ctx), None);
                        assert_eq!(sekka_context_take_forward_key(ctx), 0);
                    }
                }
                for step in 1..=starts.len() {
                    assert_eq!(
                        sekka_context_process_key_event(ctx, b'P' as u32, CTRL, 0),
                        1
                    );
                    let expected = starts[starts.len() - step];
                    assert_eq!(sekka_context_get_candidate_index(ctx), expected);
                    assert_eq!(take_output(ctx), None);
                    assert_eq!(sekka_context_take_forward_key(ctx), 0);
                }
                assert_eq!(
                    sekka_context_get_candidate_count(ctx),
                    candidates.len() as c_int
                );
                free_handles(handles);
            }

            // A single page: the next and the previous page are its head.
            let ctx = sekka_context_new();
            reselection_is_entered_for_ka_without_a_dictionary(ctx);
            sekka_context_select_candidate(ctx, 2);
            sekka_context_trigger(ctx);
            assert_eq!(sekka_context_get_candidate_index(ctx), 0);
            sekka_context_select_candidate(ctx, 2);
            sekka_context_process_key_event(ctx, b'P' as u32, CTRL, 0);
            assert_eq!(sekka_context_get_candidate_index(ctx), 0);
            assert_eq!(take_output(ctx), None);
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_selection_key_commits_the_candidate_at_its_position_on_the_shown_page() {
        // AC2 (SC2, E2-E4): `d` commits the third candidate of the shown page without
        // forwarding; a position with no candidate does nothing; `A`, `g` and `1` keep
        // the "other key" path.
        unsafe {
            let handles = context_with_real_dicts(&paging_dict_entries());
            let ctx = handles.ctx;

            let candidates = open_kanji_window(ctx);
            assert_eq!(sekka_context_process_key_event(ctx, b'd' as u32, 0, 0), 1);
            assert_eq!(take_output(ctx), Some(candidates[2].clone()));
            assert_eq!(take_output(ctx), None);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);
            assert_eq!(preedit_string(ctx), "");
            // E5: the committed word went to the application and cannot be reselected.
            assert_eq!(sekka_context_trigger(ctx), 0);

            let candidates = open_kanji_window(ctx);
            sekka_context_trigger(ctx);
            assert_eq!(sekka_context_process_key_event(ctx, b'd' as u32, 0, 0), 1);
            assert_eq!(take_output(ctx), Some(candidates[9].clone()));
            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            // E2: on the last page a position with no candidate is consumed and changes nothing.
            let candidates = open_kanji_window(ctx);
            let last = *page_starts(candidates.len(), 7).last().unwrap();
            assert!(candidates.len() - (last as usize) < 7, "{:?}", candidates);
            sekka_context_process_key_event(ctx, b'P' as u32, CTRL, 0);
            assert_eq!(sekka_context_get_candidate_index(ctx), last);
            assert_eq!(sekka_context_process_key_event(ctx, b'l' as u32, 0, 0), 1);
            assert_eq!(take_output(ctx), None);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            assert_eq!((&*ctx).ctx.state(), ConversionState::Selecting);
            assert_eq!(sekka_context_get_candidate_index(ctx), last);
            assert_eq!(preedit_string(ctx), candidates[last as usize]);
            sekka_context_process_key_event(ctx, ESCAPE, 0, 0);
            sekka_context_reset(ctx);

            // E3/E4: an uppercase letter and keys that are not selection keys confirm the
            // selected candidate and start new romaji, as before.
            for (keysym, typed) in [(b'A' as u32, "A"), (b'g' as u32, "g"), (b'1' as u32, "1")] {
                let candidates = open_kanji_window(ctx);
                sekka_context_trigger(ctx);
                assert_eq!(sekka_context_process_key_event(ctx, keysym, 0, 0), 1);
                assert_eq!(take_output(ctx), Some(candidates[7].clone()), "{}", typed);
                assert_eq!(preedit_string(ctx), typed);
                assert_eq!(sekka_context_take_forward_key(ctx), 0);
                sekka_context_reset(ctx);
            }

            // Digits: ten candidates per page, `3` commits the third of the shown page.
            assert_eq!(
                sekka_context_set_selection_keys(ctx, c"1234567890".as_ptr()),
                1
            );
            let candidates = open_kanji_window(ctx);
            assert_eq!(sekka_context_process_key_event(ctx, b'3' as u32, 0, 0), 1);
            assert_eq!(take_output(ctx), Some(candidates[2].clone()));
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            let candidates = open_kanji_window(ctx);
            sekka_context_trigger(ctx);
            assert_eq!(sekka_context_get_candidate_index(ctx), 10);
            assert_eq!(sekka_context_process_key_event(ctx, b'3' as u32, 0, 0), 1);
            assert_eq!(take_output(ctx), Some(candidates[12].clone()));
            // With digits, a letter of the old keys is an "other key".
            let candidates = open_kanji_window(ctx);
            assert_eq!(sekka_context_process_key_event(ctx, b'd' as u32, 0, 0), 1);
            assert_eq!(take_output(ctx), Some(candidates[0].clone()));
            assert_eq!(preedit_string(ctx), "d");

            free_handles(handles);
        }
    }

    #[test]
    fn enter_in_the_candidate_window_commits_and_forwards_like_the_first_candidate() {
        // AC3 (SC1, N8): Enter, KP_Enter and Ctrl-M commit the selected candidate and
        // set the forward flag, the same output as Enter on the staged first candidate.
        unsafe {
            let handles = context_with_real_dicts(&paging_dict_entries());
            let ctx = handles.ctx;

            // Enter on the staged first candidate (unchanged).
            for ch in "Kanji".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            assert_eq!(sekka_context_process_key_event(ctx, RETURN, 0, 0), 1);
            let staged_output = take_output(ctx);
            assert_eq!(staged_output, Some("漢字".to_string()));
            assert_eq!(sekka_context_take_forward_key(ctx), 1);

            // `Kanji` Ctrl-J Ctrl-J Enter gives the same output.
            for (keysym, modifiers) in [
                (RETURN, 0u32),
                (KP_ENTER, 0),
                (b'm' as u32, CTRL),
                (b'M' as u32, CTRL),
            ] {
                open_kanji_window(ctx);
                assert_eq!(
                    sekka_context_process_key_event(ctx, keysym, modifiers, 0),
                    1
                );
                assert_eq!(take_output(ctx), staged_output, "keysym={:#x}", keysym);
                assert_eq!(take_output(ctx), None);
                assert_eq!(sekka_context_take_forward_key(ctx), 1);
                assert_eq!(sekka_context_get_candidate_count(ctx), 0);
                assert_eq!(preedit_string(ctx), "");
            }

            // On another page, the selected candidate is committed and learned like
            // any commit: it comes first at the next conversion.
            let candidates = open_kanji_window(ctx);
            sekka_context_trigger(ctx);
            assert_eq!(sekka_context_process_key_event(ctx, RETURN, 0, 0), 1);
            assert_eq!(take_output(ctx), Some(candidates[7].clone()));
            assert_eq!(sekka_context_take_forward_key(ctx), 1);
            for ch in "Kanji".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            assert_eq!(preedit_string(ctx), candidates[7]);

            free_handles(handles);
        }
    }

    #[test]
    fn selection_keys_work_in_the_registration_window_and_enter_finishes() {
        // AC3 (E6): inside word registration a selection key puts the candidate into
        // the word being assembled, the keys set while registering apply there, and
        // Enter finishes the registration.
        unsafe {
            let handles = context_with_real_dicts(&paging_dict_entries());
            let ctx = handles.ctx;
            for ch in "Kanji".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            sekka_context_trigger(ctx);
            assert_eq!(
                sekka_context_process_key_event(ctx, b'r' as u32, CTRL, 0),
                1
            );
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert_eq!(
                sekka_context_set_selection_keys(ctx, c"1234567890".as_ptr()),
                1
            );

            let candidates = open_kanji_window(ctx);
            sekka_context_trigger(ctx);
            assert_eq!(sekka_context_get_candidate_index(ctx), 10);
            assert_eq!(sekka_context_process_key_event(ctx, b'2' as u32, 0, 0), 1);
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);
            assert_eq!(preedit_string(ctx), candidates[11]);
            assert_eq!(take_output(ctx), None);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            assert_eq!(sekka_context_process_key_event(ctx, RETURN, 0, 0), 1);
            assert_eq!(take_output(ctx), Some(candidates[11].clone()));
            assert_eq!(sekka_context_is_registering(ctx), 0);
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            free_handles(handles);
        }
    }

    #[test]
    fn cancel_after_moving_pages_returns_to_the_candidate_before_reselection() {
        // AC3 (E7): Esc and Ctrl-G after a page move put back the staged candidate.
        unsafe {
            let handles = context_with_real_dicts(&paging_dict_entries());
            let ctx = handles.ctx;
            for (keysym, modifiers) in [(ESCAPE, 0u32), (b'G' as u32, CTRL)] {
                open_kanji_window(ctx);
                sekka_context_trigger(ctx);
                sekka_context_trigger(ctx);
                assert_ne!(sekka_context_get_candidate_index(ctx), 0);
                assert_eq!(
                    sekka_context_process_key_event(ctx, keysym, modifiers, 0),
                    1
                );
                assert_eq!(sekka_context_get_candidate_count(ctx), 0);
                assert_eq!(preedit_string(ctx), "漢字");
                assert_eq!(take_output(ctx), None);
                assert_eq!(sekka_context_take_forward_key(ctx), 0);
                sekka_context_reset(ctx);
            }
            free_handles(handles);
        }
    }

    #[test]
    fn hint_narrowed_candidates_are_split_into_pages() {
        // AC3 (E8): the candidates the hint narrowed are what the pages split.
        unsafe {
            let words = |list: &[&str]| list.iter().map(|w| DictEntry::new(*w)).collect();
            let handles = context_with_real_dicts(&[
                ("かんじ", words(&["漢字", "幹事", "換字", "監事", "字幕"])),
                ("じ", words(&["字", "時"])),
            ]);
            let ctx = handles.ctx;
            assert_eq!(sekka_context_set_hint_key(ctx, SEMI), 1);
            assert_eq!(sekka_context_set_selection_keys(ctx, c"as".as_ptr()), 1);
            for ch in "Kanji;ji".chars() {
                assert_eq!(sekka_context_process_key_event(ctx, ch as u32, 0, 0), 1);
            }
            sekka_context_trigger(ctx);
            sekka_context_trigger(ctx);
            let narrowed = window_candidates(ctx);
            assert_eq!(narrowed, vec!["漢字", "換字", "字幕"]);

            sekka_context_trigger(ctx);
            assert_eq!(sekka_context_get_candidate_index(ctx), 2);
            sekka_context_trigger(ctx);
            assert_eq!(sekka_context_get_candidate_index(ctx), 0);
            sekka_context_process_key_event(ctx, b'P' as u32, CTRL, 0);
            assert_eq!(sekka_context_get_candidate_index(ctx), 2);
            assert_eq!(sekka_context_process_key_event(ctx, b'a' as u32, 0, 0), 1);
            assert_eq!(take_output(ctx), Some("字幕".to_string()));
            free_handles(handles);
        }
    }

    // === M021: a hint after Ctrl-J through the C ABI ===

    const ESC: Ev = Ev::P(ESCAPE, 0);
    const CTRL_G: Ev = Ev::P(b'G' as u32, CTRL);

    /// The keys of `typed`, with `^` standing for the trigger (Ctrl-J)
    fn hint_keys(typed: &str) -> Vec<Ev> {
        typed
            .chars()
            .map(|c| if c == '^' { Ev::T } else { Ev::P(c as u32, 0) })
            .collect()
    }

    /// Runs `events` on a fresh context of the hint dictionary (hint key `;`)
    /// and returns what they produced with the candidate window then open, or
    /// an empty list when it is closed. Nothing is committed afterwards.
    unsafe fn hint_run(events: &[Ev]) -> (Outcome, Vec<String>) {
        unsafe {
            let handles = hint_context(SEMI, OFF, true);
            let out = run_events(handles.ctx, events);
            let window = if sekka_context_get_candidate_count(handles.ctx) > 0 {
                window_candidates(handles.ctx)
            } else {
                Vec::new()
            };
            free_handles(handles);
            (out, window)
        }
    }

    /// The candidate window `typed` + Ctrl-J + Ctrl-J opens on a fresh context
    unsafe fn hint_window_of(typed: &str) -> Vec<String> {
        unsafe {
            let mut events = hint_keys(typed);
            events.extend([Ev::T, Ev::T]);
            let (_, window) = hint_run(&events);
            assert!(!window.is_empty(), "{}", typed);
            window
        }
    }

    #[test]
    fn hint_after_conversion_from_the_staged_candidate_narrows_like_a_hint_before_it() {
        // SC1, N1
        unsafe {
            let handles = hint_context(SEMI, OFF, true);
            let ctx = handles.ctx;
            let staged = run_events(ctx, &hint_keys("Kandou^"));
            assert_eq!(staged.preedit, "感動");
            let semi = run_events(ctx, &[Ev::P(SEMI, 0)]);
            assert_eq!(semi.consumed, vec![1]);
            assert_eq!(semi.forwarded, vec![0]);
            assert_eq!(semi.output, "");
            assert_eq!(semi.preedit, "Kandou;");
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);
            let typed = run_events(ctx, &hint_keys("aida"));
            assert_eq!(typed.output, "");
            assert_eq!(typed.preedit, "Kandou;aida");
            let narrowed = run_events(ctx, &[Ev::T]);
            assert_eq!(narrowed.preedit, "間道");
            assert_eq!(narrowed.output, "");
            sekka_context_trigger(ctx);
            assert_eq!(window_candidates(ctx), hint_window_of("Kandou;aida"));
            let enter = run_events(ctx, &[ESC, Ev::P(RETURN, 0)]);
            assert_eq!(enter.output, "間道");
            free_handles(handles);
        }
    }

    #[test]
    fn hint_after_conversion_takes_any_hint_body_and_ignores_the_hint_case() {
        // SC1, E1
        unsafe {
            for (typed, first) in [
                ("Wa^;heiwa^", "和"),
                ("Kandou^;Aida^", "間道"),
                ("Kandou^;aida^", "間道"),
            ] {
                let (out, _) = hint_run(&hint_keys(typed));
                assert_eq!(out.preedit, first, "{}", typed);
                assert_eq!(out.output, "", "{}", typed);
            }
            let mut events = hint_keys("Kandou^;Aida^");
            events.push(Ev::T);
            assert_eq!(hint_run(&events).1, hint_window_of("Kandou;aida"));
        }
    }

    #[test]
    fn hint_after_conversion_keeps_the_held_slash() {
        // SC1, E2
        unsafe {
            let handles = hint_context(SEMI, OFF, true);
            let ctx = handles.ctx;
            let mut events = hint_keys("Linux");
            events.push(Ev::P(b'/' as u32, 0));
            events.extend(hint_keys("Nihongo^"));
            let converted = run_events(ctx, &events);
            assert_eq!(converted.output, "Linux");
            assert_eq!(converted.preedit, "日本語");
            let semi = run_events(ctx, &[Ev::P(SEMI, 0)]);
            assert_eq!(semi.output, "");
            assert_eq!(semi.preedit, "/Nihongo;");
            let back = run_events(ctx, &[ESC]);
            assert_eq!(back.preedit, "日本語");
            assert_eq!(back.output, "");
            // An empty hint converts the body alone, the `/` still dropped.
            let again = run_events(ctx, &[Ev::P(SEMI, 0), Ev::T]);
            assert_eq!(again.preedit, "日本語");
            assert_eq!(again.output, "");
            free_handles(handles);
        }
    }

    #[test]
    fn hint_after_conversion_from_the_reselection_closes_the_window() {
        // SC2, E3, E4, N2
        unsafe {
            // From the head of the window, after a page move, and with the
            // second candidate selected.
            let full = hint_window_of("Kandou");
            assert!(full.len() > 7, "{:?}", full);
            for moves in [vec![], vec![Ev::P(b'N' as u32, CTRL)], vec![]] {
                let handles = hint_context(SEMI, OFF, true);
                let ctx = handles.ctx;
                run_events(ctx, &hint_keys("Kandou^^"));
                run_events(ctx, &moves);
                if moves.is_empty() {
                    sekka_context_select_candidate(ctx, 1);
                }
                assert_ne!(preedit_string(ctx), "感動");
                let semi = run_events(ctx, &[Ev::P(SEMI, 0)]);
                assert_eq!(semi.consumed, vec![1]);
                assert_eq!(semi.forwarded, vec![0]);
                assert_eq!(semi.output, "");
                assert_eq!(semi.preedit, "Kandou;");
                assert_eq!(sekka_context_get_candidate_count(ctx), 0);
                // `a` and `d` are labels in the window but romaji here.
                let typed = run_events(ctx, &hint_keys("aida"));
                assert_eq!(typed.output, "");
                assert_eq!(typed.preedit, "Kandou;aida");
                let narrowed = run_events(ctx, &[Ev::T]);
                assert_eq!(narrowed.preedit, "間道");
                assert_eq!(narrowed.output, "");
                assert_eq!(sekka_context_get_candidate_count(ctx), 0);
                free_handles(handles);
            }
        }
    }

    #[test]
    fn hint_after_conversion_after_a_kind_switch_returns_to_the_romaji() {
        // SC2, E3
        unsafe {
            for switch in *b"UIK" {
                let mut events = hint_keys("Kandou^");
                events.push(Ev::P(switch as u32, CTRL));
                events.extend(hint_keys(";"));
                let (semi, _) = hint_run(&events);
                assert_eq!(semi.preedit, "Kandou;");
                assert_eq!(semi.output, "");
                events.extend(hint_keys("aida^"));
                let (narrowed, _) = hint_run(&events);
                assert_eq!(narrowed.preedit, "間道");
                assert_eq!(narrowed.output, "");
            }
        }
    }

    #[test]
    fn hint_after_conversion_esc_and_ctrl_g_go_back_to_the_display_before_the_hint_key() {
        // SC3, E5, N3
        unsafe {
            for cancel in [ESC, CTRL_G] {
                for (before, shown) in [
                    ("Kandou^", "感動"),
                    ("Kandou^^", "感動"),
                    ("Kandou^", "カンドウ"),
                ] {
                    let mut events = hint_keys(before);
                    if before == "Kandou^^" {
                        events.push(Ev::P(b'N' as u32, CTRL));
                    }
                    if shown == "カンドウ" {
                        events.push(Ev::P(b'K' as u32, CTRL));
                    }
                    events.extend(hint_keys(";ai"));
                    events.push(cancel);
                    let (out, window) = hint_run(&events);
                    assert_eq!(out.preedit, shown, "{}", before);
                    assert_eq!(out.output, "", "{}", before);
                    assert_eq!(*out.consumed.last().unwrap(), 1, "{}", before);
                    assert_eq!(*out.forwarded.last().unwrap(), 0, "{}", before);
                    assert!(window.is_empty());

                    // Back on the staged candidate, the next Esc acts as there:
                    // it commits the candidate and forwards the key.
                    events.push(ESC);
                    let (after, _) = hint_run(&events);
                    assert_eq!(after.output, shown, "{}", before);
                    assert_eq!(after.preedit, "");
                    assert_eq!(*after.forwarded.last().unwrap(), 1);
                }
            }
        }
    }

    #[test]
    fn hint_after_conversion_backspace_deletes_one_character_at_a_time() {
        // SC3, E6
        unsafe {
            let handles = hint_context(SEMI, OFF, true);
            let ctx = handles.ctx;
            run_events(ctx, &hint_keys("Kandou^;ai"));
            for expected in ["Kandou;a", "Kandou;"] {
                let out = run_events(ctx, &[Ev::P(BACKSPACE, 0)]);
                assert_eq!(out.preedit, expected);
                assert_eq!(out.output, "");
            }
            // With the hint key still there, Esc goes back.
            assert_eq!(run_events(ctx, &[ESC]).preedit, "感動");
            run_events(ctx, &hint_keys(";a"));
            let out = run_events(ctx, &[Ev::P(BACKSPACE, 0), Ev::P(BACKSPACE, 0)]);
            assert_eq!(out.preedit, "Kandou");
            assert_eq!(out.output, "");
            // The hint key is gone, and so is the way back: Esc commits the
            // romaji as it is and forwards the key.
            let esc = run_events(ctx, &[ESC]);
            assert_eq!(esc.output, "Kandou");
            assert_eq!(esc.forwarded, vec![1]);
            assert_eq!(esc.preedit, "");
            free_handles(handles);
        }
    }

    #[test]
    fn hint_after_conversion_that_keeps_nothing_gives_the_body_candidates() {
        // SC4, E7, E8
        unsafe {
            let body = hint_window_of("Kandou");
            for hint in [";heiwa", ";xyzq", ";", ";aid", ";ai;da"] {
                let mut events = hint_keys("Kandou^");
                events.extend(hint_keys(hint));
                events.extend([Ev::T, Ev::T]);
                let (out, window) = hint_run(&events);
                assert_eq!(window, body, "{}", hint);
                assert_eq!(out.preedit, "感動", "{}", hint);
                assert_eq!(out.output, "", "{}", hint);
            }
        }
    }

    #[test]
    fn hint_after_conversion_leaves_bodies_that_take_no_hint_and_sticky_shift_as_before() {
        // SC4, N4
        unsafe {
            let run = |hint: u32, options, events: &[Ev]| {
                let handles = hint_context(hint, options, true);
                let out = run_events(handles.ctx, events);
                free_handles(handles);
                out
            };
            for body in ["kandou", "OkonaU", ">teki"] {
                let mut events = hint_keys(body);
                events.extend(hint_keys("^;aida^"));
                events.push(Ev::P(RETURN, 0));
                let on = run(SEMI, OFF, &events);
                assert_eq!(on, run(0, OFF, &events), "{}", body);
                // The `;` committed the converted word first, as before.
                assert!(!on.output.is_empty(), "{}", body);
                assert!(!on.output.starts_with(body), "{:?}", on);
            }
            let events = hint_keys("Kandou^;aida^");
            let both = run(SEMI, STICKY, &events);
            assert_eq!(both, run(0, STICKY, &events));
            assert_ne!(both.preedit, "間道");
        }
    }

    #[test]
    fn hint_after_conversion_commits_the_display_before_the_hint_key_on_focus() {
        // SC5, E9
        unsafe {
            for (before, shown) in [("Kandou^", "感動"), ("Kandou^^", "感動")] {
                let handles = hint_context(SEMI, OFF, true);
                let ctx = handles.ctx;
                run_events(ctx, &hint_keys(before));
                if before == "Kandou^^" {
                    run_events(ctx, &[Ev::P(b'N' as u32, CTRL)]);
                }
                run_events(ctx, &hint_keys(";ai"));
                sekka_context_finalize_for_reset(ctx);
                assert_eq!(take_output(ctx).as_deref(), Some(shown));
                assert_eq!(take_output(ctx), None);
                sekka_context_reset(ctx);
                assert_eq!(preedit_string(ctx), "");

                // A real focus loss (reset alone) commits nothing.
                run_events(ctx, &hint_keys("Kandou^;ai"));
                sekka_context_reset(ctx);
                assert_eq!(take_output(ctx), None);
                assert_eq!(preedit_string(ctx), "");
                free_handles(handles);
            }
        }
    }

    #[test]
    fn hint_after_conversion_learns_and_registers_only_the_body_reading() {
        // SC5, N5
        unsafe {
            let handles = hint_context(SEMI, OFF, true);
            let ctx = handles.ctx;
            let user = &(*handles.user_dict).dict;
            run_events(ctx, &hint_keys("Kandou^;"));
            // The staged candidate was neither committed nor learned.
            assert!(user.lookup("かんどう").unwrap().is_empty());
            let out = run_events(ctx, &hint_keys("aida^"));
            assert_eq!(out.output, "");
            let enter = run_events(ctx, &[Ev::P(RETURN, 0)]);
            assert_eq!(enter.output, "間道");
            let learned = user.lookup("かんどう").unwrap();
            assert_eq!(learned[0].word, "間道", "{:?}", learned);
            for reading in ["あいだ", "かんどうあいだ"] {
                assert!(user.lookup(reading).unwrap().is_empty(), "{}", reading);
            }

            // Ctrl-R in the reselection of a hint after Ctrl-J.
            run_events(ctx, &hint_keys("Kandou^;aida^^"));
            assert_eq!(
                sekka_context_process_key_event(ctx, b'R' as u32, CTRL, 0),
                1
            );
            assert_eq!(reg_reading_string(ctx), "かんどう");
            sekka_context_reset(ctx);
            free_handles(handles);
        }
    }

    #[test]
    fn hint_after_conversion_shows_the_romaji_and_the_narrowed_guide() {
        // SC5
        unsafe {
            let handles = hint_context(SEMI, OFF, true);
            let ctx = handles.ctx;
            let out = run_events(ctx, &hint_keys("Kandou^;aida"));
            assert_eq!(out.preedit, "Kandou;aida");
            let guide = sekka_context_get_guide(ctx);
            assert_eq!(CStr::from_ptr(guide).to_str().unwrap(), "[間道]");
            sekka_free_string(guide);
            free_handles(handles);
        }
    }

    #[test]
    fn hint_after_conversion_works_in_the_innermost_registration_step() {
        // SC1, SC3 inside word registration
        unsafe {
            let handles = hint_context(SEMI, OFF, true);
            let ctx = handles.ctx;
            run_events(ctx, &hint_keys("Kanji^"));
            run_events(ctx, &[Ev::P(b'R' as u32, CTRL)]);
            assert_eq!(sekka_context_is_registering(ctx), 1);
            run_events(ctx, &hint_keys("Kandou^;ai"));
            assert_eq!((&*ctx).ctx.active().get_preedit(), "Kandou;ai");
            run_events(ctx, &[ESC]);
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert_eq!((&*ctx).ctx.active().get_preedit(), "感動");
            run_events(ctx, &hint_keys(";aida^"));
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert_eq!((&*ctx).ctx.active().get_preedit(), "間道");
            let enter = run_events(ctx, &[Ev::P(RETURN, 0)]);
            assert_eq!(sekka_context_is_registering(ctx), 0);
            assert_eq!(enter.output, "間道");
            free_handles(handles);
        }
    }

    // === Windows walking skeleton: the key entry point, the key query and the
    // Windows key mapping ===

    const KABI_SHIFT: u32 = 0x1;
    const KABI_CTRL: u32 = 0x4;
    const KABI_ALT: u32 = 0x8;

    /// One key event: (keysym, modifiers, is_release)
    type KabiEvent = (u32, u32, bool);

    /// The dictionary the key tests convert with (headwords of the key table in
    /// fcitx5-sekka's docs/usage.md)
    fn kabi_dict_entries() -> Vec<(&'static str, Vec<DictEntry>)> {
        let words = |list: &[&str]| list.iter().map(|w| DictEntry::new(*w)).collect();
        vec![
            ("かんじ", words(&["漢字", "感じ"])),
            ("おこなu", words(&["行"])),
            ("か", words(&["蚊", "火"])),
        ]
    }

    /// A new context on the given dictionaries
    unsafe fn kabi_context(handles: &RealDictHandles) -> *mut SekkaContextFfi {
        unsafe {
            let ctx = sekka_context_new();
            assert!(!ctx.is_null());
            let mut dicts = [handles.master_dict, handles.user_dict];
            sekka_context_set_dictionaries(ctx, dicts.as_mut_ptr(), 2);
            ctx
        }
    }

    /// Everything a frontend can see after a key event
    #[derive(Debug, PartialEq)]
    struct KabiSeen {
        consumed: c_int,
        forward: c_int,
        outputs: Vec<String>,
        preedit: String,
        cursor: c_int,
        index: c_int,
        candidates: Vec<String>,
        registering: c_int,
        guide: String,
    }

    /// Reads (and drains) what a frontend sees after a key event
    unsafe fn kabi_seen(ctx: *mut SekkaContextFfi, consumed: c_int) -> KabiSeen {
        unsafe {
            let forward = sekka_context_take_forward_key(ctx);
            let mut outputs = Vec::new();
            while let Some(out) = take_output(ctx) {
                outputs.push(out);
            }
            let guide_ptr = sekka_context_get_guide(ctx);
            let guide = CStr::from_ptr(guide_ptr).to_str().unwrap().to_string();
            sekka_free_string(guide_ptr);
            KabiSeen {
                consumed,
                forward,
                outputs,
                preedit: preedit_string(ctx),
                cursor: sekka_context_get_preedit_cursor_pos(ctx),
                index: sekka_context_get_candidate_index(ctx),
                candidates: window_candidates(ctx),
                registering: sekka_context_is_registering(ctx),
                guide,
            }
        }
    }

    unsafe fn kabi_handle(ctx: *mut SekkaContextFfi, ev: KabiEvent) -> c_int {
        unsafe { sekka_context_handle_key(ctx, ev.0, ev.1, ev.2 as c_int) }
    }

    unsafe fn kabi_query(ctx: *mut SekkaContextFfi, ev: KabiEvent) -> c_int {
        unsafe { sekka_context_query_key(ctx, ev.0, ev.1, ev.2 as c_int) }
    }

    fn kabi_press(keysym: u32, modifiers: u32) -> KabiEvent {
        (keysym, modifiers, false)
    }

    /// The presses that type `text` (an uppercase letter with Shift, as
    /// `sekka_keysym_from_windows_key` reads Shift+letter)
    fn kabi_typing(text: &str) -> Vec<KabiEvent> {
        text.chars()
            .map(|c| {
                let shift = if c.is_ascii_uppercase() {
                    KABI_SHIFT
                } else {
                    0
                };
                kabi_press(c as u32, shift)
            })
            .collect()
    }

    /// One starting state of the key table: the SandS option, the trigger keys
    /// (None keeps a new context's) and the events that lead to it
    struct KabiState {
        name: &'static str,
        sands: bool,
        triggers: Option<Vec<u32>>,
        events: Vec<KabiEvent>,
    }

    fn kabi_states() -> Vec<KabiState> {
        let ctrl_j = kabi_press(0x4A, KABI_CTRL);
        let ctrl_r = kabi_press(0x52, KABI_CTRL);
        let space = kabi_press(0x20, 0);
        let staged = [kabi_typing("Kanji"), vec![ctrl_j]].concat();
        let state = |name, sands, triggers: Option<Vec<u32>>, events: Vec<KabiEvent>| KabiState {
            name,
            sands,
            triggers,
            events,
        };
        vec![
            state("empty", false, None, vec![]),
            state("romaji", false, None, kabi_typing("Kanji")),
            state("staged before the D-12 flush", false, None, staged.clone()),
            state(
                "after the D-12 flush",
                false,
                None,
                [staged.clone(), kabi_typing("ok")].concat(),
            ),
            state(
                "candidate window",
                false,
                None,
                [staged.clone(), vec![ctrl_j]].concat(),
            ),
            state(
                "word registration",
                false,
                None,
                [staged.clone(), vec![ctrl_r]].concat(),
            ),
            state(
                "word registration with romaji",
                false,
                None,
                [staged.clone(), vec![ctrl_r], kabi_typing("ka")].concat(),
            ),
            state("SandS idle", true, None, vec![]),
            state("SandS Space held", true, None, vec![space]),
            state(
                "SandS Space held after romaji",
                true,
                None,
                [kabi_typing("ka"), vec![space]].concat(),
            ),
            state(
                "SandS Space held with Space as a trigger",
                true,
                Some(vec![0x6A, KABI_CTRL, 0x20, 0]),
                [kabi_typing("Kanji"), vec![space]].concat(),
            ),
        ]
    }

    /// The key table: every key of the key table in fcitx5-sekka's docs/usage.md and more
    fn kabi_keys() -> Vec<(u32, u32)> {
        let mut keys = Vec::new();
        for c in b'a'..=b'z' {
            keys.push((c as u32, 0));
            keys.push(((c - 0x20) as u32, KABI_SHIFT));
        }
        for c in b'0'..=b'9' {
            keys.push((c as u32, 0));
        }
        for c in *b"-;/.,@[]:'" {
            keys.push((c as u32, 0));
        }
        for c in *b">!(+?=`~\"" {
            keys.push((c as u32, KABI_SHIFT));
        }
        for sym in [
            0x20, 0xFF08, 0xFF09, 0xFF0D, 0xFF1B, 0xFF51, 0xFF52, 0xFF53, 0xFF54, 0xFF50, 0xFF57,
            0xFF55, 0xFF56, 0xFFFF, 0xFF8D,
        ] {
            keys.push((sym, 0));
        }
        keys.push((0x20, KABI_SHIFT));
        for c in *b"JGNPUIKSRM" {
            keys.push((c as u32, KABI_CTRL));
        }
        keys.push((b'j' as u32, KABI_CTRL));
        keys.push((b'f' as u32, KABI_ALT));
        keys.push((b'F' as u32, KABI_ALT | KABI_SHIFT));
        keys.push((b'd' as u32, KABI_ALT));
        keys.push((0xFF51, KABI_ALT));
        keys.push((0xFFE1, KABI_SHIFT)); // a lone Shift
        keys.push((0xFFE3, KABI_CTRL)); // a lone Ctrl
        keys
    }

    /// Two contexts on the same dictionaries, both brought to `state` event by
    /// event (so both see the same dictionary at every step)
    unsafe fn kabi_pair(
        handles: &RealDictHandles,
        state: &KabiState,
    ) -> (*mut SekkaContextFfi, *mut SekkaContextFfi) {
        unsafe {
            let a = kabi_context(handles);
            let b = kabi_context(handles);
            for ctx in [a, b] {
                assert_eq!(
                    sekka_context_set_key_options(ctx, state.sands as c_int, 0, 0),
                    1
                );
                if let Some(keys) = &state.triggers {
                    assert_eq!(
                        sekka_context_set_trigger_keys(ctx, keys.as_ptr(), keys.len() / 2),
                        1
                    );
                }
            }
            for &ev in &state.events {
                let ca = kabi_handle(a, ev);
                let cb = kabi_handle(b, ev);
                assert_eq!(
                    kabi_seen(a, ca),
                    kabi_seen(b, cb),
                    "setup of {}",
                    state.name
                );
            }
            (a, b)
        }
    }

    /// The verdict `sekka_context_query_key` must give for a result of
    /// `sekka_context_handle_key`
    fn kabi_verdict(seen: &KabiSeen) -> c_int {
        match (seen.consumed, seen.forward) {
            (0, _) => SEKKA_KEY_PASS,
            (_, 0) => SEKKA_KEY_EAT,
            _ => SEKKA_KEY_COMMIT_AND_FORWARD,
        }
    }

    #[test]
    fn query_matches_production_for_every_key_in_every_state() {
        unsafe {
            let mut verdicts = std::collections::BTreeSet::new();
            for state in kabi_states() {
                let handles = context_with_real_dicts(&kabi_dict_entries());
                for (keysym, modifiers) in kabi_keys() {
                    for release in [false, true] {
                        let ev = (keysym, modifiers, release);
                        let (a, b) = kabi_pair(&handles, &state);
                        let asked = kabi_query(a, ev);
                        let consumed = kabi_handle(b, ev);
                        let seen = kabi_seen(b, consumed);
                        assert_eq!(
                            asked,
                            kabi_verdict(&seen),
                            "state {}, key {:#x}/{:#x}, release {}: {:?}",
                            state.name,
                            keysym,
                            modifiers,
                            release,
                            seen
                        );
                        verdicts.insert(asked);
                        sekka_context_free(a);
                        sekka_context_free(b);
                    }
                }
                free_handles(handles);
            }
            // The table reaches all three verdicts.
            assert_eq!(verdicts.len(), 3, "{verdicts:?}");
        }
    }

    #[test]
    fn query_matches_production_before_and_after_the_d12_flush() {
        unsafe {
            let handles = context_with_real_dicts(&kabi_dict_entries());
            let ctx = kabi_context(&handles);
            for ev in kabi_typing("Kanji") {
                assert_eq!(kabi_query(ctx, ev), SEKKA_KEY_EAT);
                assert_eq!(kabi_handle(ctx, ev), 1);
            }
            let ctrl_j = kabi_press(0x4A, KABI_CTRL);
            assert_eq!(kabi_query(ctx, ctrl_j), SEKKA_KEY_EAT);
            assert_eq!(kabi_handle(ctx, ctrl_j), 1);
            assert_eq!(preedit_string(ctx), "漢字");
            // Before the flush: Enter commits the staged word and forwards;
            // a letter commits it and starts new romaji.
            let enter = kabi_press(0xFF0D, 0);
            assert_eq!(kabi_query(ctx, enter), SEKKA_KEY_COMMIT_AND_FORWARD);
            let o = kabi_press(b'o' as u32, 0);
            assert_eq!(kabi_query(ctx, o), SEKKA_KEY_EAT);
            assert_eq!(kabi_handle(ctx, o), 1);
            assert_eq!(take_output(ctx).as_deref(), Some("漢字"));
            assert_eq!(sekka_context_take_forward_key(ctx), 0);
            // After the flush: Enter commits the romaji and forwards.
            assert_eq!(kabi_query(ctx, enter), SEKKA_KEY_COMMIT_AND_FORWARD);
            assert_eq!(kabi_handle(ctx, enter), 1);
            assert_eq!(sekka_context_take_forward_key(ctx), 1);
            assert_eq!(take_output(ctx).as_deref(), Some("o"));
            // Nothing left: Enter passes.
            assert_eq!(kabi_query(ctx, enter), SEKKA_KEY_PASS);
            assert_eq!(kabi_handle(ctx, enter), 0);
            sekka_context_free(ctx);
            free_handles(handles);
        }
    }

    #[test]
    fn query_matches_production_on_a_null_context() {
        unsafe {
            assert_eq!(
                sekka_context_query_key(ptr::null(), b'a' as u32, 0, 0),
                SEKKA_KEY_PASS
            );
        }
    }

    #[test]
    fn query_leaves_state_unchanged_in_every_state() {
        unsafe {
            let probes = [
                kabi_press(0xFF0D, 0),
                kabi_press(b'a' as u32, 0),
                kabi_press(0x4A, KABI_CTRL),
                kabi_press(0x20, 0),
                (0x20, 0, true),
                kabi_press(0xFF08, 0),
                kabi_press(0xFF1B, 0),
                kabi_press(b's' as u32, 0),
            ];
            for state in kabi_states() {
                let handles = context_with_real_dicts(&kabi_dict_entries());
                for (keysym, modifiers) in kabi_keys() {
                    for release in [false, true] {
                        let ev = (keysym, modifiers, release);
                        let (a, b) = kabi_pair(&handles, &state);
                        for probe in probes.iter().copied().chain([ev]) {
                            kabi_query(a, probe);
                        }
                        let before_a = kabi_seen(a, 0);
                        let before_b = kabi_seen(b, 0);
                        assert_eq!(before_a, before_b, "state {}", state.name);
                        let ca = kabi_handle(a, ev);
                        let seen_a = kabi_seen(a, ca);
                        let cb = kabi_handle(b, ev);
                        let seen_b = kabi_seen(b, cb);
                        assert_eq!(
                            seen_a, seen_b,
                            "state {}, key {:#x}/{:#x}, release {}",
                            state.name, keysym, modifiers, release
                        );
                        sekka_context_free(a);
                        sekka_context_free(b);
                    }
                }
                free_handles(handles);
            }
        }
    }

    /// The candidate window a fresh context shows for `Kanji` + Ctrl-J Ctrl-J
    unsafe fn kabi_kanji_window(handles: &RealDictHandles) -> Vec<String> {
        unsafe {
            let ctx = kabi_context(handles);
            for ev in kabi_typing("Kanji") {
                kabi_handle(ctx, ev);
            }
            kabi_handle(ctx, kabi_press(0x4A, KABI_CTRL));
            kabi_handle(ctx, kabi_press(0x4A, KABI_CTRL));
            let list = window_candidates(ctx);
            sekka_context_free(ctx);
            list
        }
    }

    #[test]
    fn query_leaves_state_unchanged_and_learns_nothing() {
        unsafe {
            let handles = context_with_real_dicts(&kabi_dict_entries());
            let before = kabi_kanji_window(&handles);
            assert_eq!(before[..2], ["漢字", "感じ"]);

            // The candidate window with the second candidate selected: Enter,
            // a letter or Space would commit and learn 感じ.
            let ctx = kabi_context(&handles);
            for ev in kabi_typing("Kanji") {
                kabi_handle(ctx, ev);
            }
            kabi_handle(ctx, kabi_press(0x4A, KABI_CTRL));
            kabi_handle(ctx, kabi_press(0x4A, KABI_CTRL));
            sekka_context_select_candidate(ctx, 1);
            let seen = kabi_seen(ctx, 0);
            for ev in [
                kabi_press(0xFF0D, 0),
                kabi_press(b'a' as u32, 0),
                kabi_press(0x20, 0),
                kabi_press(b'M' as u32, KABI_CTRL),
                kabi_press(0xFF51, 0),
            ] {
                assert_ne!(kabi_query(ctx, ev), SEKKA_KEY_PASS);
            }
            assert_eq!(kabi_seen(ctx, 0), seen);
            assert_eq!(kabi_kanji_window(&handles), before);

            // Handling the key for real does learn, so the check above can fail.
            assert_eq!(kabi_handle(ctx, kabi_press(0xFF0D, 0)), 1);
            assert_eq!(take_output(ctx).as_deref(), Some("感じ"));
            assert_eq!(kabi_kanji_window(&handles)[..2], ["感じ", "漢字"]);
            sekka_context_free(ctx);
            free_handles(handles);
        }
    }

    #[test]
    fn query_leaves_state_unchanged_for_registration_enter() {
        unsafe {
            let handles = context_with_real_dicts(&kabi_dict_entries());
            let ctx = kabi_context(&handles);
            for ev in kabi_typing("Kanji") {
                kabi_handle(ctx, ev);
            }
            kabi_handle(ctx, kabi_press(0x4A, KABI_CTRL));
            kabi_handle(ctx, kabi_press(0x52, KABI_CTRL));
            for ev in kabi_typing("ka") {
                kabi_handle(ctx, ev);
            }
            let before = kabi_kanji_window(&handles);
            let seen = kabi_seen(ctx, 0);
            assert_eq!(seen.registering, 1);
            // Enter would register `ka` under かんじ and save the user dictionary.
            assert_eq!(kabi_query(ctx, kabi_press(0xFF0D, 0)), SEKKA_KEY_EAT);
            assert_eq!(kabi_seen(ctx, 0), seen);
            assert_eq!(kabi_kanji_window(&handles), before);

            // Handling Enter for real registers the typed `ka` first under かんじ.
            assert_eq!(kabi_handle(ctx, kabi_press(0xFF0D, 0)), 1);
            assert_eq!(kabi_kanji_window(&handles)[0], "ka");
            sekka_context_free(ctx);
            free_handles(handles);
        }
    }

    // --- sekka_context_set_trigger_keys and normalization ---

    #[test]
    fn trigger_keys_normalize_like_fcitx5() {
        use crate::key_map::normalize_key;
        assert_eq!(normalize_key(0x6A, KABI_CTRL), (0x4A, KABI_CTRL));
        assert_eq!(normalize_key(0x4A, KABI_CTRL), (0x4A, KABI_CTRL));
        assert_eq!(
            normalize_key(0x6A, KABI_CTRL | KABI_SHIFT),
            (0x4A, KABI_CTRL | KABI_SHIFT)
        );
        assert_eq!(normalize_key(0x61, KABI_SHIFT), (0x41, 0));
        assert_eq!(normalize_key(0x41, KABI_SHIFT), (0x41, 0));
        assert_eq!(normalize_key(0x61, 0), (0x61, 0));
        assert_eq!(normalize_key(b'!' as u32, KABI_SHIFT), (b'!' as u32, 0));
        assert_eq!(
            normalize_key(b'!' as u32, KABI_SHIFT | KABI_ALT),
            (b'!' as u32, KABI_ALT)
        );
        assert_eq!(normalize_key(0x20, KABI_SHIFT), (0x20, KABI_SHIFT));
        assert_eq!(normalize_key(0x20, 0), (0x20, 0));
        assert_eq!(normalize_key(0xFF0D, KABI_SHIFT), (0xFF0D, KABI_SHIFT));
        assert_eq!(normalize_key(0xFE20, KABI_SHIFT), (0xFF09, KABI_SHIFT));
        assert_eq!(normalize_key(0xFFE3, KABI_CTRL), (0xFFE3, 0));
        assert_eq!(
            normalize_key(0xFFE1, KABI_SHIFT | KABI_CTRL),
            (0xFFE1, KABI_CTRL)
        );
        // Bits other than Shift, Ctrl, Alt and Super are dropped.
        assert_eq!(
            normalize_key(0x6A, KABI_CTRL | 0x2 | 0x10),
            (0x4A, KABI_CTRL)
        );
    }

    /// Types `Kanji`, presses `key` and returns the preedit
    unsafe fn kabi_kanji_then(ctx: *mut SekkaContextFfi, key: KabiEvent) -> (c_int, String) {
        unsafe {
            sekka_context_reset(ctx);
            for ev in kabi_typing("Kanji") {
                kabi_handle(ctx, ev);
            }
            let consumed = kabi_handle(ctx, key);
            let preedit = preedit_string(ctx);
            sekka_context_take_forward_key(ctx);
            while take_output(ctx).is_some() {}
            (consumed, preedit)
        }
    }

    #[test]
    fn trigger_keys_default_is_ctrl_j_in_either_case() {
        unsafe {
            let handles = context_with_real_dicts(&kabi_dict_entries());
            let ctx = kabi_context(&handles);
            for key in [kabi_press(0x4A, KABI_CTRL), kabi_press(0x6A, KABI_CTRL)] {
                assert_eq!(kabi_kanji_then(ctx, key), (1, "漢字".to_string()));
            }
            // Ctrl+Shift+J is another key: it commits the romaji and forwards.
            assert_eq!(
                kabi_kanji_then(ctx, kabi_press(0x4A, KABI_CTRL | KABI_SHIFT)),
                (1, String::new())
            );
            sekka_context_free(ctx);
            free_handles(handles);
        }
    }

    #[test]
    fn trigger_keys_replace_the_set() {
        unsafe {
            let handles = context_with_real_dicts(&kabi_dict_entries());
            let ctx = kabi_context(&handles);
            // Uppercase in the set, lowercase on the key.
            let keys = [0x4B_u32, KABI_CTRL, 0xFF0D, KABI_SHIFT];
            assert_eq!(sekka_context_set_trigger_keys(ctx, keys.as_ptr(), 2), 1);
            assert_eq!(
                kabi_kanji_then(ctx, kabi_press(0x6B, KABI_CTRL)),
                (1, "漢字".to_string())
            );
            assert_eq!(
                kabi_kanji_then(ctx, kabi_press(0xFF0D, KABI_SHIFT)),
                (1, "漢字".to_string())
            );
            // Ctrl-J is no longer a trigger key: it commits the romaji as it is.
            let (consumed, preedit) = kabi_kanji_then(ctx, kabi_press(0x4A, KABI_CTRL));
            assert_eq!((consumed, preedit.as_str()), (1, ""));
            // The other entry points keep their meaning.
            sekka_context_reset(ctx);
            for ev in kabi_typing("Kanji") {
                kabi_handle(ctx, ev);
            }
            assert_eq!(sekka_context_trigger(ctx), 1);
            assert_eq!(preedit_string(ctx), "漢字");

            // No trigger key at all (a NULL array is fine for 0): Ctrl-K is the
            // katakana kind key again and Ctrl-J commits the romaji as it is.
            assert_eq!(sekka_context_set_trigger_keys(ctx, ptr::null(), 0), 1);
            let (_, preedit) = kabi_kanji_then(ctx, kabi_press(0x4B, KABI_CTRL));
            assert_eq!(preedit, "カンジ");
            let (_, preedit) = kabi_kanji_then(ctx, kabi_press(0x4A, KABI_CTRL));
            assert_eq!(preedit, "");
            sekka_context_free(ctx);
            free_handles(handles);
        }
    }

    #[test]
    fn trigger_keys_rejects_bad_arguments_and_keeps_the_set() {
        unsafe {
            let handles = context_with_real_dicts(&kabi_dict_entries());
            let ctx = kabi_context(&handles);
            let many = [0x4B_u32, KABI_CTRL].repeat(17);
            assert_eq!(sekka_context_set_trigger_keys(ctx, many.as_ptr(), 17), 0);
            assert_eq!(sekka_context_set_trigger_keys(ctx, ptr::null(), 1), 0);
            assert_eq!(
                sekka_context_set_trigger_keys(ptr::null_mut(), many.as_ptr(), 1),
                0
            );
            // Still Ctrl-J.
            assert_eq!(
                kabi_kanji_then(ctx, kabi_press(0x4A, KABI_CTRL)),
                (1, "漢字".to_string())
            );
            // Sixteen is accepted.
            assert_eq!(sekka_context_set_trigger_keys(ctx, many.as_ptr(), 16), 1);
            assert_eq!(
                kabi_kanji_then(ctx, kabi_press(0x4B, KABI_CTRL)),
                (1, "漢字".to_string())
            );
            sekka_context_free(ctx);
            free_handles(handles);
        }
    }

    #[test]
    fn trigger_keys_with_space_make_a_sands_tap_convert() {
        unsafe {
            let handles = context_with_real_dicts(&kabi_dict_entries());
            let ctx = kabi_context(&handles);
            assert_eq!(sekka_context_set_key_options(ctx, 1, 0, 0), 1);
            let keys = [0x6A_u32, KABI_CTRL, 0x20, 0];
            assert_eq!(sekka_context_set_trigger_keys(ctx, keys.as_ptr(), 2), 1);
            assert!(ctx.as_ref().unwrap().keys.options().sands_enabled);
            assert!(ctx.as_ref().unwrap().keys.options().space_is_trigger);
            for ev in kabi_typing("Kanji") {
                kabi_handle(ctx, ev);
            }
            assert_eq!(kabi_handle(ctx, kabi_press(0x20, 0)), 1);
            assert_eq!(preedit_string(ctx), "Kanji");
            assert_eq!(kabi_handle(ctx, (0x20, 0, true)), 1);
            assert_eq!(preedit_string(ctx), "漢字");
            assert_eq!(sekka_context_take_forward_key(ctx), 0);

            // Without Space in the set the tap is a Space again.
            let keys = [0x6A_u32, KABI_CTRL];
            assert_eq!(sekka_context_set_trigger_keys(ctx, keys.as_ptr(), 1), 1);
            assert!(!ctx.as_ref().unwrap().keys.options().space_is_trigger);
            assert!(ctx.as_ref().unwrap().keys.options().sands_enabled);
            sekka_context_free(ctx);
            free_handles(handles);
        }
    }

    #[test]
    fn trigger_keys_space_without_sands_converts_on_press() {
        unsafe {
            let handles = context_with_real_dicts(&kabi_dict_entries());
            let ctx = kabi_context(&handles);
            let keys = [0x20_u32, 0];
            assert_eq!(sekka_context_set_trigger_keys(ctx, keys.as_ptr(), 1), 1);
            assert_eq!(
                kabi_kanji_then(ctx, kabi_press(0x20, 0)),
                (1, "漢字".to_string())
            );
            sekka_context_free(ctx);
            free_handles(handles);
        }
    }

    // --- sekka_context_handle_key against the existing functions ---

    /// fcitx5-sekka's `SekkaState::keyEvent` decision, written out with the
    /// existing functions (the trigger keys are given literally)
    unsafe fn kabi_fcitx5_order(
        ctx: *mut SekkaContextFfi,
        sands: bool,
        triggers: &[(u32, u32)],
        ev: KabiEvent,
    ) -> c_int {
        unsafe {
            let (keysym, modifiers, release) = ev;
            let lone_modifier = matches!(keysym, 0xFFE1..=0xFFE4 | 0xFFE7..=0xFFEE);
            if lone_modifier {
                0
            } else if release {
                sekka_context_process_key_event(ctx, keysym, modifiers, 1)
            } else if sands && keysym == 0x20 && modifiers == 0 {
                sekka_context_process_key_event(ctx, keysym, modifiers, 0)
            } else if triggers.contains(&(keysym, modifiers)) {
                sekka_context_trigger(ctx)
            } else {
                sekka_context_process_key_event(ctx, keysym, modifiers, 0)
            }
        }
    }

    #[test]
    fn handle_key_follows_the_fcitx5_order_for_every_key_in_every_state() {
        unsafe {
            for state in kabi_states() {
                let handles = context_with_real_dicts(&kabi_dict_entries());
                // The normalized forms of the state's trigger keys, written out.
                let triggers: Vec<(u32, u32)> = match &state.triggers {
                    None => vec![(0x4A, KABI_CTRL), (0x6A, KABI_CTRL)],
                    Some(_) => vec![(0x4A, KABI_CTRL), (0x6A, KABI_CTRL), (0x20, 0)],
                };
                for (keysym, modifiers) in kabi_keys() {
                    for release in [false, true] {
                        let ev = (keysym, modifiers, release);
                        let (a, b) = kabi_pair(&handles, &state);
                        let ca = kabi_handle(a, ev);
                        let seen_a = kabi_seen(a, ca);
                        let cb = kabi_fcitx5_order(b, state.sands, &triggers, ev);
                        let seen_b = kabi_seen(b, cb);
                        assert_eq!(
                            seen_a, seen_b,
                            "state {}, key {:#x}/{:#x}, release {}",
                            state.name, keysym, modifiers, release
                        );
                        sekka_context_free(a);
                        sekka_context_free(b);
                    }
                }
                free_handles(handles);
            }
        }
    }

    #[test]
    fn handle_key_ignores_lone_modifiers_and_null() {
        unsafe {
            let ctx = sekka_context_new();
            sekka_context_set_key_options(ctx, 1, 0, 0);
            for ev in kabi_typing("ka") {
                assert_eq!(kabi_handle(ctx, ev), 1);
            }
            for sym in [
                0xFFE1, 0xFFE2, 0xFFE3, 0xFFE4, 0xFFE7, 0xFFE8, 0xFFE9, 0xFFEA, 0xFFEB, 0xFFEC,
                0xFFED, 0xFFEE,
            ] {
                for release in [0, 1] {
                    assert_eq!(sekka_context_handle_key(ctx, sym, KABI_SHIFT, release), 0);
                    assert_eq!(sekka_context_query_key(ctx, sym, KABI_SHIFT, release), 0);
                }
            }
            assert_eq!(preedit_string(ctx), "ka");
            assert_eq!(
                sekka_context_handle_key(ptr::null_mut(), b'a' as u32, 0, 0),
                0
            );
            sekka_context_free(ctx);
        }
    }

    // --- sekka_keysym_from_windows_key ---

    /// Calls the C ABI and returns the result, or None for 0
    fn kabi_win(
        vk: u32,
        scan: u32,
        extended: bool,
        ch: u32,
        ch_plain: u32,
        modifiers: u32,
    ) -> Option<(u32, u32)> {
        let mut keysym = 0xDEAD_u32;
        let mut mods = 0xBEEF_u32;
        let ok = unsafe {
            sekka_keysym_from_windows_key(
                vk,
                scan,
                extended as c_int,
                ch,
                ch_plain,
                modifiers,
                &mut keysym,
                &mut mods,
            )
        };
        if ok == 1 {
            Some((keysym, mods))
        } else {
            assert_eq!((keysym, mods), (0xDEAD, 0xBEEF), "nothing is written on 0");
            None
        }
    }

    #[test]
    fn windows_key_map_vk_0x21_to_0x2e_never_become_symbols() {
        for vk in 0x21..=0x2E_u32 {
            for ch in [0, vk] {
                let (keysym, mods) = kabi_win(vk, 0, false, ch, ch, 0).expect("mapped");
                assert!(
                    !(0x20..=0x7E).contains(&keysym),
                    "VK {vk:#x} became {keysym:#x}"
                );
                assert_eq!(mods, 0);
            }
        }
        assert_eq!(kabi_win(0x21, 0x49, true, 0, 0, 0), Some((0xFF55, 0)));
        assert_eq!(kabi_win(0x22, 0x51, true, 0, 0, 0), Some((0xFF56, 0)));
        assert_eq!(kabi_win(0x23, 0x4F, true, 0, 0, 0), Some((0xFF57, 0)));
        assert_eq!(kabi_win(0x24, 0x47, true, 0, 0, 0), Some((0xFF50, 0)));
        assert_eq!(kabi_win(0x25, 0x4B, true, 0, 0, 0), Some((0xFF51, 0)));
        assert_eq!(kabi_win(0x26, 0x48, true, 0, 0, 0), Some((0xFF52, 0)));
        assert_eq!(kabi_win(0x27, 0x4D, true, 0, 0, 0), Some((0xFF53, 0)));
        assert_eq!(kabi_win(0x28, 0x50, true, 0, 0, 0), Some((0xFF54, 0)));
        assert_eq!(kabi_win(0x2D, 0x52, true, 0, 0, 0), Some((0xFF63, 0)));
        assert_eq!(kabi_win(0x2E, 0x53, true, 0, 0, 0), Some((0xFFFF, 0)));
    }

    #[test]
    fn windows_key_map_letters_and_modifiers() {
        // Ctrl+J: ToUnicodeEx gives LF with Ctrl, `j` without.
        assert_eq!(
            kabi_win(0x4A, 0x24, false, 0x0A, b'j' as u32, KABI_CTRL),
            Some((0x4A, KABI_CTRL))
        );
        assert_eq!(
            kabi_win(0x47, 0x22, false, 0x07, b'g' as u32, KABI_CTRL),
            Some((0x47, KABI_CTRL))
        );
        // Ctrl+Shift+J and Super+j are the uppercase letter too.
        assert_eq!(
            kabi_win(0x4A, 0x24, false, 0x0A, b'J' as u32, KABI_CTRL | KABI_SHIFT),
            Some((0x4A, KABI_CTRL | KABI_SHIFT))
        );
        assert_eq!(
            kabi_win(0x4A, 0x24, false, b'j' as u32, b'j' as u32, 0x40),
            Some((0x4A, 0x40))
        );
        // Shift+K is `K` with Shift.
        assert_eq!(
            kabi_win(0x4B, 0x25, false, b'K' as u32, b'K' as u32, KABI_SHIFT),
            Some((b'K' as u32, KABI_SHIFT))
        );
        assert_eq!(
            kabi_win(0x4B, 0x25, false, b'k' as u32, b'k' as u32, 0),
            Some((b'k' as u32, 0))
        );
        // Alt+F is `f`, Alt+Shift+F is `F` (the character without Ctrl and Alt).
        assert_eq!(
            kabi_win(0x46, 0x21, false, 0, b'f' as u32, KABI_ALT),
            Some((b'f' as u32, KABI_ALT))
        );
        assert_eq!(
            kabi_win(0x46, 0x21, false, 0, b'F' as u32, KABI_ALT | KABI_SHIFT),
            Some((b'F' as u32, KABI_ALT | KABI_SHIFT))
        );
        // Shift with a symbol is the symbol (JIS layout: Shift+. is `>`).
        assert_eq!(
            kabi_win(0xBE, 0x34, false, b'>' as u32, b'>' as u32, KABI_SHIFT),
            Some((b'>' as u32, KABI_SHIFT))
        );
        // Ctrl with a digit, where ToUnicodeEx gives nothing with Ctrl.
        assert_eq!(
            kabi_win(0x31, 0x02, false, 0, b'1' as u32, KABI_CTRL),
            Some((b'1' as u32, KABI_CTRL))
        );
        // Space.
        assert_eq!(kabi_win(0x20, 0x39, false, 0x20, 0x20, 0), Some((0x20, 0)));
        // Unknown modifier bits are dropped.
        assert_eq!(
            kabi_win(0x41, 0x1E, false, b'a' as u32, b'a' as u32, 0x2 | 0x100),
            Some((b'a' as u32, 0))
        );
    }

    #[test]
    fn windows_key_map_non_printing_keys() {
        // Enter, Tab, BackSpace and Escape come from the table, not from the
        // control character ToUnicodeEx gives.
        assert_eq!(
            kabi_win(0x0D, 0x1C, false, 0x0D, 0x0D, 0),
            Some((0xFF0D, 0))
        );
        assert_eq!(kabi_win(0x0D, 0x1C, true, 0x0D, 0x0D, 0), Some((0xFF0D, 0)));
        assert_eq!(
            kabi_win(0x09, 0x0F, false, 0x09, 0x09, 0),
            Some((0xFF09, 0))
        );
        assert_eq!(
            kabi_win(0x09, 0x0F, false, 0x09, 0x09, KABI_SHIFT),
            Some((0xFF09, KABI_SHIFT))
        );
        assert_eq!(
            kabi_win(0x08, 0x0E, false, 0x08, 0x08, 0),
            Some((0xFF08, 0))
        );
        assert_eq!(
            kabi_win(0x1B, 0x01, false, 0x1B, 0x1B, 0),
            Some((0xFF1B, 0))
        );
        assert_eq!(
            kabi_win(0x25, 0x4B, true, 0, 0, KABI_ALT),
            Some((0xFF51, KABI_ALT))
        );
        assert_eq!(kabi_win(0x70, 0x3B, false, 0, 0, 0), Some((0xFFBE, 0)));
        assert_eq!(kabi_win(0x87, 0, false, 0, 0, 0), Some((0xFFBE + 23, 0)));
    }

    #[test]
    fn windows_key_map_vk_packet() {
        assert_eq!(
            kabi_win(0xE7, 0, false, 0x3042, 0, 0),
            Some((0x0100_3042, 0))
        );
        assert_eq!(
            kabi_win(0xE7, 0, false, b'a' as u32, 0, 0),
            Some((b'a' as u32, 0))
        );
        assert_eq!(kabi_win(0xE7, 0, false, 0xE9, 0, 0), Some((0xE9, 0)));
        assert_eq!(
            kabi_win(0xE7, 0, false, 0x1F600, 0, 0),
            Some((0x0101_F600, 0))
        );
        assert_eq!(kabi_win(0xE7, 0, false, 0, 0, 0), None);
    }

    #[test]
    fn windows_key_map_lone_modifiers_left_and_right() {
        assert_eq!(
            kabi_win(0xA0, 0x2A, false, 0, 0, KABI_SHIFT),
            Some((0xFFE1, KABI_SHIFT))
        );
        assert_eq!(
            kabi_win(0xA1, 0x36, false, 0, 0, KABI_SHIFT),
            Some((0xFFE2, KABI_SHIFT))
        );
        assert_eq!(
            kabi_win(0x10, 0x2A, false, 0, 0, KABI_SHIFT),
            Some((0xFFE1, KABI_SHIFT))
        );
        assert_eq!(
            kabi_win(0x10, 0x36, false, 0, 0, KABI_SHIFT),
            Some((0xFFE2, KABI_SHIFT))
        );
        assert_eq!(
            kabi_win(0xA2, 0x1D, false, 0, 0, KABI_CTRL),
            Some((0xFFE3, KABI_CTRL))
        );
        assert_eq!(
            kabi_win(0xA3, 0x1D, true, 0, 0, KABI_CTRL),
            Some((0xFFE4, KABI_CTRL))
        );
        assert_eq!(
            kabi_win(0x11, 0x1D, false, 0, 0, KABI_CTRL),
            Some((0xFFE3, KABI_CTRL))
        );
        assert_eq!(
            kabi_win(0x11, 0x1D, true, 0, 0, KABI_CTRL),
            Some((0xFFE4, KABI_CTRL))
        );
        assert_eq!(
            kabi_win(0xA4, 0x38, false, 0, 0, KABI_ALT),
            Some((0xFFE9, KABI_ALT))
        );
        assert_eq!(
            kabi_win(0xA5, 0x38, true, 0, 0, KABI_ALT),
            Some((0xFFEA, KABI_ALT))
        );
        assert_eq!(
            kabi_win(0x12, 0x38, false, 0, 0, KABI_ALT),
            Some((0xFFE9, KABI_ALT))
        );
        assert_eq!(
            kabi_win(0x12, 0x38, true, 0, 0, KABI_ALT),
            Some((0xFFEA, KABI_ALT))
        );
        assert_eq!(kabi_win(0x5B, 0x5B, true, 0, 0, 0x40), Some((0xFFEB, 0x40)));
        assert_eq!(kabi_win(0x5C, 0x5C, true, 0, 0, 0x40), Some((0xFFEC, 0x40)));
        // The mapped modifiers are lone modifier keys for the key entry point.
        for keysym in [
            0xFFE1, 0xFFE2, 0xFFE3, 0xFFE4, 0xFFE9, 0xFFEA, 0xFFEB, 0xFFEC,
        ] {
            assert!(crate::key_map::is_lone_modifier_key(keysym));
        }
    }

    #[test]
    fn windows_key_map_keys_without_a_keysym_and_null_outputs() {
        // Caps Lock, an IME key and a dead key give nothing.
        assert_eq!(kabi_win(0x14, 0x3A, false, 0, 0, 0), None);
        assert_eq!(kabi_win(0x19, 0, false, 0, 0, 0), None);
        assert_eq!(kabi_win(0xDE, 0x28, false, 0, 0, 0), None);
        // A control character alone is not a key.
        assert_eq!(kabi_win(0x41, 0x1E, false, 0x01, 0x7F, 0), None);
        unsafe {
            let mut out = 0_u32;
            assert_eq!(
                sekka_keysym_from_windows_key(0x41, 0, 0, 0x61, 0x61, 0, ptr::null_mut(), &mut out),
                0
            );
            assert_eq!(
                sekka_keysym_from_windows_key(0x41, 0, 0, 0x61, 0x61, 0, &mut out, ptr::null_mut()),
                0
            );
            assert_eq!(out, 0);
        }
    }

    #[test]
    fn windows_key_map_feeds_the_key_entry_point() {
        // Shift+K a n j i Ctrl+J, mapped from Windows key events, converts.
        unsafe {
            let handles = context_with_real_dicts(&kabi_dict_entries());
            let ctx = kabi_context(&handles);
            let events = [
                (0x4B, b'K', b'K', KABI_SHIFT),
                (0x41, b'a', b'a', 0),
                (0x4E, b'n', b'n', 0),
                (0x4A, b'j', b'j', 0),
                (0x49, b'i', b'i', 0),
                (0x4A, 0x0A, b'j', KABI_CTRL),
            ];
            for (vk, ch, plain, mods) in events {
                let (keysym, mods) =
                    kabi_win(vk, 0, false, ch as u32, plain as u32, mods).expect("mapped");
                assert_eq!(sekka_context_handle_key(ctx, keysym, mods, 0), 1);
            }
            assert_eq!(preedit_string(ctx), "漢字");
            sekka_context_free(ctx);
            free_handles(handles);
        }
    }

    // --- sekka_keysym_from_ibus_key ---

    const IBUS_LOCK: u32 = 1 << 1;
    const IBUS_MOD2: u32 = 1 << 4;
    const IBUS_MOD4: u32 = 1 << 6;
    const IBUS_HANDLED: u32 = 1 << 24;
    const IBUS_FORWARD: u32 = 1 << 25;
    const IBUS_SUPER: u32 = 1 << 26;
    const IBUS_RELEASE: u32 = 1 << 30;

    /// Calls the C ABI and returns the result, or None for 0
    fn kabi_ibus(keyval: u32, keycode: u32, state: u32) -> Option<(u32, u32, bool)> {
        let mut keysym = 0xDEAD_u32;
        let mut mods = 0xBEEF_u32;
        let mut release: c_int = 7;
        let ok = unsafe {
            sekka_keysym_from_ibus_key(keyval, keycode, state, &mut keysym, &mut mods, &mut release)
        };
        if ok == 1 {
            assert!(release == 0 || release == 1);
            Some((keysym, mods, release == 1))
        } else {
            assert_eq!(ok, 0);
            assert_eq!(
                (keysym, mods, release),
                (0xDEAD, 0xBEEF, 7),
                "nothing is written on 0"
            );
            None
        }
    }

    /// (keyval, state) rows of the IBus key table
    const IBUS_ROWS: &[(u32, u32)] = &[
        (0x6A, KABI_CTRL),
        (0x4A, KABI_CTRL | KABI_SHIFT),
        (0x4A, KABI_CTRL | IBUS_LOCK),
        (0x4B, KABI_SHIFT),
        (0x6B, KABI_SHIFT),
        (0x61, IBUS_MOD4),
        (0x61, IBUS_SUPER),
        (0x6A, KABI_CTRL | IBUS_MOD2),
        (0x64, 0x8),
        (0x44, 0x8 | KABI_SHIFT),
        (0x6A, KABI_CTRL | IBUS_RELEASE),
        (0xFE20, KABI_SHIFT),
        (0xFF0D, 0),
        (0xFF08, 0),
        (0x61, IBUS_HANDLED | IBUS_FORWARD | (1 << 8) | (1 << 12)),
    ];

    #[test]
    fn ibus_key_map_matches_the_pure_function() {
        for &(keyval, state) in IBUS_ROWS {
            let expected = keysym_from_ibus_key(keyval, 0, state);
            assert!(expected.is_some());
            assert_eq!(
                kabi_ibus(keyval, 0, state),
                expected,
                "keyval {keyval:#X}, state {state:#X}"
            );
        }
        // A few rows spelled out across the boundary.
        assert_eq!(
            kabi_ibus(0x6A, 0, KABI_CTRL),
            Some((0x4A, KABI_CTRL, false))
        );
        assert_eq!(
            kabi_ibus(0x4A, 0, KABI_CTRL | KABI_SHIFT),
            Some((0x4A, KABI_CTRL | KABI_SHIFT, false))
        );
        assert_eq!(kabi_ibus(0x61, 0, IBUS_SUPER), Some((0x41, 0x40, false)));
        assert_eq!(
            kabi_ibus(0x6A, 0, KABI_CTRL | IBUS_RELEASE),
            Some((0x4A, KABI_CTRL, true))
        );
        assert_eq!(
            kabi_ibus(0xFE20, 0, KABI_SHIFT),
            Some((0xFF09, KABI_SHIFT, false))
        );
    }

    #[test]
    fn ibus_key_map_null_outputs_and_keyval_zero() {
        assert_eq!(kabi_ibus(0, 0, 0), None);
        assert_eq!(kabi_ibus(0, 44, KABI_CTRL | IBUS_RELEASE), None);
        unsafe {
            let mut sym = 0_u32;
            let mut mods = 0_u32;
            let mut release: c_int = 0;
            assert_eq!(
                sekka_keysym_from_ibus_key(
                    0x6A,
                    0,
                    KABI_CTRL | IBUS_RELEASE,
                    ptr::null_mut(),
                    &mut mods,
                    &mut release
                ),
                0
            );
            assert_eq!(
                sekka_keysym_from_ibus_key(
                    0x6A,
                    0,
                    KABI_CTRL | IBUS_RELEASE,
                    &mut sym,
                    ptr::null_mut(),
                    &mut release
                ),
                0
            );
            assert_eq!(
                sekka_keysym_from_ibus_key(
                    0x6A,
                    0,
                    KABI_CTRL | IBUS_RELEASE,
                    &mut sym,
                    &mut mods,
                    ptr::null_mut()
                ),
                0
            );
            assert_eq!((sym, mods, release), (0, 0, 0));
        }
    }

    /// Types `Kanji` as IBus sends it, then `last` (keyval, state), each pressed
    /// and released through the mapping; returns the preedit state, the
    /// preedit and the committed text
    unsafe fn ibus_kanji_then(last: (u32, u32)) -> (c_int, String, Vec<String>) {
        unsafe {
            let handles = context_with_real_dicts(&kabi_dict_entries());
            let ctx = kabi_context(&handles);
            let events = [
                (0x4B, KABI_SHIFT),
                (0x61, 0),
                (0x6E, 0),
                (0x6A, 0),
                (0x69, 0),
                last,
            ];
            for (keyval, state) in events {
                let (keysym, mods, release) = kabi_ibus(keyval, 30, state).expect("mapped");
                assert!(!release);
                assert_eq!(sekka_context_handle_key(ctx, keysym, mods, 0), 1);
                let (keysym, mods, release) =
                    kabi_ibus(keyval, 30, state | IBUS_RELEASE).expect("mapped");
                assert!(release);
                sekka_context_handle_key(ctx, keysym, mods, 1);
            }
            let seen = (
                sekka_context_get_preedit_state(ctx),
                preedit_string(ctx),
                std::iter::from_fn(|| take_output(ctx)).collect(),
            );
            sekka_context_free(ctx);
            free_handles(handles);
            seen
        }
    }

    #[test]
    fn ibus_key_map_feeds_the_key_entry_point() {
        // E3, E4: `Kanji` then Ctrl-J as IBus sends it with j+Ctrl or with
        // J+Ctrl under Caps Lock, pressed and released, converts once.
        for ctrl_j in [(0x6A, KABI_CTRL), (0x4A, KABI_CTRL | IBUS_LOCK)] {
            assert_eq!(
                unsafe { ibus_kanji_then(ctrl_j) },
                (SEKKA_PREEDIT_CONVERTED, "漢字".to_string(), Vec::new()),
                "Ctrl-J {ctrl_j:?}"
            );
        }
        // E3: J+Ctrl+Shift is the key fcitx5-sekka passes for Ctrl+Shift+J,
        // (J, Shift|Ctrl), which is not the default trigger key there either
        // (see trigger_keys_default_is_ctrl_j_in_either_case): it commits the
        // romaji, as the same key fed directly does.
        assert_eq!(
            kabi_ibus(0x4A, 0, KABI_CTRL | KABI_SHIFT),
            Some((0x4A, KABI_CTRL | KABI_SHIFT, false))
        );
        let via_ibus = unsafe { ibus_kanji_then((0x4A, KABI_CTRL | KABI_SHIFT)) };
        unsafe {
            let handles = context_with_real_dicts(&kabi_dict_entries());
            let ctx = kabi_context(&handles);
            let (_, fcitx5_preedit) =
                kabi_kanji_then(ctx, kabi_press(0x4A, KABI_CTRL | KABI_SHIFT));
            assert_eq!(via_ibus.1, fcitx5_preedit);
            sekka_context_free(ctx);
            free_handles(handles);
        }
        assert_eq!(
            via_ibus,
            (
                SEKKA_PREEDIT_EMPTY,
                String::new(),
                vec!["Kanji".to_string()]
            )
        );
        // Without a dictionary the mapped Ctrl-J still converts.
        unsafe {
            let ctx = sekka_context_new();
            for (keyval, state) in [(0x4B, KABI_SHIFT), (0x61, 0), (0x4A, KABI_CTRL | IBUS_LOCK)] {
                let (keysym, mods, _) = kabi_ibus(keyval, 0, state).expect("mapped");
                assert_eq!(sekka_context_handle_key(ctx, keysym, mods, 0), 1);
            }
            assert_eq!(
                sekka_context_get_preedit_state(ctx),
                SEKKA_PREEDIT_CONVERTED
            );
            sekka_context_free(ctx);
        }
    }

    // === M024: candidate pages, labels, key settings and the preedit state ===

    /// What the page functions return: (page start, candidates on the page,
    /// page count, current page)
    unsafe fn page_of(ctx: *mut SekkaContextFfi) -> (c_int, c_int, c_int, c_int) {
        unsafe {
            (
                sekka_context_get_page_start(ctx),
                sekka_context_get_page_candidate_count(ctx),
                sekka_context_get_page_count(ctx),
                sekka_context_get_current_page(ctx),
            )
        }
    }

    /// `sekka_context_get_page_label` as a `String` (`None` for NULL)
    unsafe fn page_label(ctx: *mut SekkaContextFfi, position: c_int) -> Option<String> {
        unsafe {
            let ptr = sekka_context_get_page_label(ctx, position);
            if ptr.is_null() {
                None
            } else {
                let s = CStr::from_ptr(ptr).to_str().unwrap().to_string();
                sekka_free_string(ptr);
                Some(s)
            }
        }
    }

    /// Every label of the shown page
    unsafe fn page_labels(ctx: *mut SekkaContextFfi) -> Vec<String> {
        unsafe {
            let count = sekka_context_get_page_candidate_count(ctx);
            (0..count)
                .map(|i| page_label(ctx, i).expect("a label for every candidate"))
                .collect()
        }
    }

    /// fcitx5-sekka's `SekkaCandidateList` (`sekkacandidatelist.cpp`): the
    /// constructor's `(index / size) * size`, `loadCandidates`'
    /// `min(size, total - start)`, `totalPages` and `currentPage`
    fn candidate_list_formula(total: i32, index: i32, size: i32) -> (i32, i32, i32, i32) {
        if total == 0 {
            return (-1, 0, 0, -1);
        }
        let start = if index >= 0 { (index / size) * size } else { 0 };
        let count = size.min(total - start).max(0);
        let pages = (total + size - 1) / size;
        (start, count, pages, start / size)
    }

    /// Checks the page functions and the labels against the formula for the
    /// current state of `ctx`
    unsafe fn assert_page_matches_formula(ctx: *mut SekkaContextFfi, keys: &str) {
        unsafe {
            let total = sekka_context_get_candidate_count(ctx);
            let index = sekka_context_get_candidate_index(ctx);
            let size = keys.chars().count() as i32;
            let expected = candidate_list_formula(total, index, size);
            assert_eq!(page_of(ctx), expected, "total {} index {}", total, index);
            let labels: Vec<String> = keys
                .chars()
                .take(expected.1 as usize)
                .map(|k| format!("{}. ", k))
                .collect();
            assert_eq!(page_labels(ctx), labels, "total {} index {}", total, index);
            assert_eq!(page_label(ctx, expected.1), None);
            assert_eq!(page_label(ctx, -1), None);
            assert_eq!(page_label(ctx, size), None);
        }
    }

    /// `count` dictionary words for かんじ
    fn kanji_words(count: usize) -> Vec<DictEntry> {
        (0..count)
            .map(|i| DictEntry::new(format!("語{}", i)))
            .collect()
    }

    /// Opens the `Kanji` window on a dictionary of `words` words, checks that
    /// it holds `total` candidates and walks every candidate, checking the page
    /// functions at each
    unsafe fn walk_kanji_window(words: usize, total: i32, keys: &str) {
        unsafe {
            let handles = context_with_real_dicts(&[("かんじ", kanji_words(words))]);
            let ctx = handles.ctx;
            let keys_c = CString::new(keys).unwrap();
            assert_eq!(sekka_context_set_selection_keys(ctx, keys_c.as_ptr()), 1);
            open_kanji_window(ctx);
            assert_eq!(sekka_context_get_candidate_count(ctx), total);
            for index in 0..total {
                sekka_context_select_candidate(ctx, index);
                assert_eq!(sekka_context_get_candidate_index(ctx), index);
                assert_page_matches_formula(ctx, keys);
            }
            free_handles(handles);
        }
    }

    #[test]
    fn e1_page_functions_follow_the_candidate_list_formula() {
        // SC1, E1 (held-out): 0, 1, 7, 8, 14 and 15 candidates and the last page
        unsafe {
            // 0: nothing typed, typing, and the staged first candidate.
            let ctx = sekka_context_new();
            assert_page_matches_formula(ctx, "asdfjkl");
            for ch in "Ka".chars() {
                sekka_context_process_key_event(ctx, ch as u32, 0, 0);
            }
            assert_page_matches_formula(ctx, "asdfjkl");
            sekka_context_trigger(ctx);
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);
            assert_eq!(page_of(ctx), (-1, 0, 0, -1));
            assert_eq!(page_label(ctx, 0), None);
            sekka_context_free(ctx);

            // 1: a hint narrows `Kandou;aida` to 間道 alone.
            let handles = hint_context(SEMI, OFF, true);
            let ctx = handles.ctx;
            run_events(ctx, &hint_keys("Kandou;aida^^"));
            assert_eq!(window_candidates(ctx), vec!["間道".to_string()]);
            assert_page_matches_formula(ctx, "asdfjkl");
            assert_eq!(page_of(ctx), (0, 1, 1, 0));
            assert_eq!(page_labels(ctx), vec!["a. ".to_string()]);
            free_handles(handles);

            // 7, 8, 14 and 15 (the dictionary words plus four kana and
            // alphabet candidates), every page and every last page.
            for (words, total) in [(3, 7), (4, 8), (10, 14), (11, 15)] {
                walk_kanji_window(words, total, "asdfjkl");
            }
            // Ten selection keys: ten candidates a page by the same formula.
            for (words, total) in [(3, 7), (11, 15)] {
                walk_kanji_window(words, total, "1234567890");
            }

            // The last page of 15 holds one candidate and one label.
            let handles = context_with_real_dicts(&[("かんじ", kanji_words(11))]);
            let ctx = handles.ctx;
            open_kanji_window(ctx);
            sekka_context_select_candidate(ctx, 14);
            assert_eq!(page_of(ctx), (14, 1, 3, 2));
            assert_eq!(page_labels(ctx), vec!["a. ".to_string()]);
            assert_eq!(page_label(ctx, 1), None);
            free_handles(handles);
        }
    }

    #[test]
    fn page_functions_after_kanji_and_two_ctrl_j() {
        // SC1 (the page and the labels)
        unsafe {
            let handles = context_with_real_dicts(&paging_dict_entries());
            let ctx = handles.ctx;
            let all = open_kanji_window(ctx);
            let total = all.len() as c_int;
            assert_eq!(total, 16);
            assert_eq!(sekka_context_get_candidate_index(ctx), 0);
            assert_eq!(page_of(ctx), (0, 7.min(total), 3, 0));
            assert_eq!(
                page_labels(ctx),
                ["a. ", "s. ", "d. ", "f. ", "j. ", "k. ", "l. "]
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
            );

            // Ctrl-N moves to the head of the next page, Ctrl-P to the head of
            // the previous one; the page functions follow the selection.
            assert_eq!(
                sekka_context_process_key_event(ctx, b'N' as u32, CTRL, 0),
                1
            );
            assert_eq!(sekka_context_get_candidate_index(ctx), 7);
            assert_eq!(page_of(ctx), (7, 7, 3, 1));
            assert_eq!(
                sekka_context_process_key_event(ctx, b'N' as u32, CTRL, 0),
                1
            );
            assert_eq!(sekka_context_get_candidate_index(ctx), 14);
            assert_eq!(page_of(ctx), (14, 2, 3, 2));
            assert_eq!(page_labels(ctx), vec!["a. ".to_string(), "s. ".to_string()]);
            assert_eq!(
                sekka_context_process_key_event(ctx, b'P' as u32, CTRL, 0),
                1
            );
            assert_eq!(sekka_context_get_candidate_index(ctx), 7);
            assert_eq!(page_of(ctx), (7, 7, 3, 1));
            assert_page_matches_formula(ctx, "asdfjkl");

            // A label key picks from the page the functions report.
            assert_eq!(sekka_context_process_key_event(ctx, b's' as u32, 0, 0), 1);
            assert_eq!(take_output(ctx), Some(all[8].clone()));
            assert_eq!(page_of(ctx), (-1, 0, 0, -1));
            free_handles(handles);
        }
    }

    #[test]
    fn e13_ui_page_moves_stop_at_the_first_and_last_page() {
        // SC7, E13 (held-out): fcitx5-sekka's `prev`/`next`/`setPage` do
        // nothing past the ends and move the selection to the head of the page
        // otherwise, committing nothing.
        unsafe {
            let handles = context_with_real_dicts(&paging_dict_entries());
            let ctx = handles.ctx;

            // Closed window: nothing moves.
            assert_eq!(sekka_context_next_page(ctx), 0);
            assert_eq!(sekka_context_prev_page(ctx), 0);
            assert_eq!(sekka_context_select_page(ctx, 0), 0);

            let all = open_kanji_window(ctx);
            let unchanged = |ctx: *mut SekkaContextFfi, index: c_int| {
                assert_eq!(sekka_context_get_candidate_index(ctx), index);
                assert_eq!(window_candidates(ctx), all);
                assert_eq!(preedit_string(ctx), all[index as usize]);
                assert!(sekka_context_poll_output(ctx).is_null());
            };

            // The first page has no previous page.
            assert_eq!(sekka_context_prev_page(ctx), 0);
            unchanged(ctx, 0);

            // Next page: the head of the page is selected, nothing committed.
            sekka_context_select_candidate(ctx, 3);
            assert_eq!(sekka_context_next_page(ctx), 1);
            unchanged(ctx, 7);
            assert_eq!(page_of(ctx), (7, 7, 3, 1));
            assert_eq!(sekka_context_next_page(ctx), 1);
            unchanged(ctx, 14);

            // The last page has no next page.
            sekka_context_select_candidate(ctx, 15);
            assert_eq!(sekka_context_next_page(ctx), 0);
            unchanged(ctx, 15);

            assert_eq!(sekka_context_prev_page(ctx), 1);
            unchanged(ctx, 7);
            assert_eq!(sekka_context_prev_page(ctx), 1);
            unchanged(ctx, 0);

            // A page by number; out of range changes nothing.
            assert_eq!(sekka_context_select_page(ctx, 2), 1);
            unchanged(ctx, 14);
            for page in [3, -1, c_int::MAX] {
                assert_eq!(sekka_context_select_page(ctx, page), 0, "{}", page);
                unchanged(ctx, 14);
            }
            assert_eq!(sekka_context_select_page(ctx, 0), 1);
            unchanged(ctx, 0);
            assert_eq!(sekka_context_get_candidate_count(ctx), all.len() as c_int);
            free_handles(handles);
        }
    }

    #[test]
    fn e12_sticky_and_hint_keys_with_modifiers_are_turned_off() {
        // SC7, E12 (held-out), B4
        unsafe {
            let events = word_events("a;kanji");
            let with_sticky = run_with(STICKY, &events);
            let without = run_with(OFF, &events);
            assert_ne!(with_sticky, without);

            // Ctrl+; and Shift+; are not accepted: sticky shift is off.
            for modifiers in [CTRL, SHIFT, 0x8, 0x40] {
                let ctx = sekka_context_new();
                assert_eq!(sekka_context_set_key_options(ctx, 1, SEMI, 1), 1);
                assert_eq!(sekka_context_set_sticky_key(ctx, SEMI, modifiers), 0);
                assert_eq!(
                    (&*ctx).keys.options(),
                    KeyOptions {
                        sands_enabled: true,
                        sticky_keysym: 0,
                        space_is_trigger: true
                    }
                );
                assert_eq!(sekka_context_set_key_options(ctx, 0, 0, 0), 1);
                assert_eq!(sekka_context_set_sticky_key(ctx, SEMI, modifiers), 0);
                assert_eq!(run_events(ctx, &events), without, "{:#x}", modifiers);
                sekka_context_free(ctx);
            }

            // An unmodified ; is accepted and works; SandS and the trigger stay.
            let ctx = sekka_context_new();
            assert_eq!(sekka_context_set_key_options(ctx, 1, 0, 1), 1);
            assert_eq!(sekka_context_set_sticky_key(ctx, SEMI, 0), 1);
            assert_eq!(
                (&*ctx).keys.options(),
                KeyOptions {
                    sands_enabled: true,
                    sticky_keysym: SEMI,
                    space_is_trigger: true
                }
            );
            assert_eq!(sekka_context_set_sands(ctx, 0), 1);
            assert_eq!(run_events(ctx, &events), with_sticky);
            // A key the sticky shift does not accept turns it off; 0 is accepted.
            assert_eq!(sekka_context_set_sticky_key(ctx, b'a' as u32, 0), 0);
            assert_eq!((&*ctx).keys.options().sticky_keysym, 0);
            assert_eq!(sekka_context_set_sticky_key(ctx, 0, 0), 1);
            sekka_context_free(ctx);

            // The hint key: Ctrl+; is not accepted and hints are off.
            let handles = context_with_real_dicts(&hint_dict_entries());
            let ctx = handles.ctx;
            assert_eq!((&*ctx).ctx.hint_key(), None);
            let narrowed = vec!["間道".to_string()];
            assert_eq!(sekka_context_set_hint_key_with_modifiers(ctx, SEMI, 0), 1);
            for modifiers in [CTRL, SHIFT] {
                assert_eq!(
                    sekka_context_set_hint_key_with_modifiers(ctx, SEMI, modifiers),
                    0
                );
                assert_eq!((&*ctx).ctx.hint_key(), None);
                run_events(ctx, &hint_keys("Kandou;aida^^"));
                assert_ne!(window_candidates(ctx), narrowed);
                sekka_context_reset(ctx);
            }
            // An unmodified ; is accepted and narrows.
            assert_eq!(sekka_context_set_hint_key_with_modifiers(ctx, SEMI, 0), 1);
            assert_eq!((&*ctx).ctx.hint_key(), Some(';'));
            run_events(ctx, &hint_keys("Kandou;aida^^"));
            assert_eq!(window_candidates(ctx), narrowed);
            sekka_context_reset(ctx);
            // Unmodified, it is `sekka_context_set_hint_key`: a letter is refused.
            assert_eq!(
                sekka_context_set_hint_key_with_modifiers(ctx, b'a' as u32, 0),
                0
            );
            assert_eq!((&*ctx).ctx.hint_key(), None);
            assert_eq!(sekka_context_set_hint_key_with_modifiers(ctx, 0, 0), 1);
            // Sticky shift keeps a key equal to the hint key, whichever is set last.
            assert_eq!(sekka_context_set_hint_key_with_modifiers(ctx, SEMI, 0), 1);
            assert_eq!(sekka_context_set_sticky_key(ctx, SEMI, 0), 1);
            assert_eq!((&*ctx).ctx.hint_key(), None);
            assert_eq!(sekka_context_set_sticky_key(ctx, 0, 0), 1);
            assert_eq!((&*ctx).ctx.hint_key(), Some(';'));
            free_handles(handles);
        }
    }

    /// Types `Kanji` with `sekka_context_handle_key`, then presses and releases
    /// Space alone, and returns the preedit and what was committed
    unsafe fn kanji_then_space_tap(ctx: *mut SekkaContextFfi) -> (String, String) {
        unsafe {
            for ch in "Kanji".chars() {
                assert_eq!(sekka_context_handle_key(ctx, ch as u32, 0, 0), 1);
            }
            assert_eq!(sekka_context_handle_key(ctx, SPACE, 0, 0), 1);
            sekka_context_handle_key(ctx, SPACE, 0, 1);
            let mut output = String::new();
            while let Some(out) = take_output(ctx) {
                output.push_str(&out);
            }
            (preedit_string(ctx), output)
        }
    }

    #[test]
    fn sands_trigger_order_does_not_change_a_space_tap() {
        // wave-1 blocker (2): SandS and the trigger keys in either order
        unsafe {
            let with_space: [u32; 4] = [0x6A, CTRL, SPACE, 0];
            let without_space: [u32; 2] = [0x6A, CTRL];
            for sands_first in [false, true] {
                for space in [true, false] {
                    let handles = context_with_real_dicts(&[(
                        "かんじ",
                        vec![DictEntry::new("漢字"), DictEntry::new("幹事")],
                    )]);
                    let ctx = handles.ctx;
                    let keys: &[u32] = if space { &with_space } else { &without_space };
                    if sands_first {
                        assert_eq!(sekka_context_set_sands(ctx, 1), 1);
                    }
                    assert_eq!(
                        sekka_context_set_trigger_keys(ctx, keys.as_ptr(), keys.len() / 2),
                        1
                    );
                    if !sands_first {
                        assert_eq!(sekka_context_set_sands(ctx, 1), 1);
                    }
                    let options = (&*ctx).keys.options();
                    assert!(options.sands_enabled);
                    assert_eq!(options.space_is_trigger, space);
                    let (preedit, output) = kanji_then_space_tap(ctx);
                    if space {
                        assert_eq!((preedit.as_str(), output.as_str()), ("漢字", ""));
                    } else {
                        // Not a trigger: a plain Space, which commits the romaji with it.
                        assert_eq!((preedit.as_str(), output.as_str()), ("", "Kanji "));
                    }
                    free_handles(handles);
                }
            }
        }
    }

    /// `sekka_context_get_preedit_state` after running `events`
    unsafe fn state_after(ctx: *mut SekkaContextFfi, events: &[Ev]) -> c_int {
        unsafe {
            run_events(ctx, events);
            sekka_context_get_preedit_state(ctx)
        }
    }

    #[test]
    fn preedit_state_follows_input_and_conversion() {
        // wave-1 blocker (4): the boundaries of the preedit state
        unsafe {
            let handles = hint_context(SEMI, OFF, true);
            let ctx = handles.ctx;
            assert_eq!(sekka_context_get_preedit_state(ctx), SEKKA_PREEDIT_EMPTY);
            assert_eq!(state_after(ctx, &word_events("Kan")), SEKKA_PREEDIT_INPUT);
            assert_eq!(state_after(ctx, &word_events("dou")), SEKKA_PREEDIT_INPUT);
            // The staged first candidate.
            assert_eq!(state_after(ctx, &[Ev::T]), SEKKA_PREEDIT_CONVERTED);
            assert_eq!(preedit_string(ctx), "感動");
            // Reselecting, and Esc back to the staged candidate.
            assert_eq!(state_after(ctx, &[Ev::T]), SEKKA_PREEDIT_CONVERTED);
            assert_eq!(
                state_after(ctx, &[Ev::P(b'N' as u32, CTRL)]),
                SEKKA_PREEDIT_CONVERTED
            );
            assert_eq!(state_after(ctx, &[ESC]), SEKKA_PREEDIT_CONVERTED);
            assert_eq!(preedit_string(ctx), "感動");
            // Ctrl-G backs out of reselection the same way.
            assert_eq!(state_after(ctx, &[Ev::T, CTRL_G]), SEKKA_PREEDIT_CONVERTED);
            // Enter commits: the preedit is empty.
            assert_eq!(state_after(ctx, &[Ev::P(RETURN, 0)]), SEKKA_PREEDIT_EMPTY);
            sekka_context_reset(ctx);

            // Romaji typed right after the staged candidate commits it and
            // starts new input.
            let after = state_after(ctx, &hint_keys("Kandou^ka"));
            assert_eq!(after, SEKKA_PREEDIT_INPUT);
            sekka_context_reset(ctx);

            // A hint being typed before Ctrl-J is input.
            assert_eq!(
                state_after(ctx, &hint_keys("Kandou;ai")),
                SEKKA_PREEDIT_INPUT
            );
            assert_eq!(state_after(ctx, &hint_keys("da^")), SEKKA_PREEDIT_CONVERTED);
            assert_eq!(preedit_string(ctx), "間道");
            sekka_context_reset(ctx);

            // A hint typed after Ctrl-J (M021).
            let after_hint = state_after(ctx, &hint_keys("Kandou^;ai"));
            assert_eq!(after_hint, SEKKA_PREEDIT_INPUT, "{}", preedit_string(ctx));
            assert_eq!(state_after(ctx, &hint_keys("da^")), SEKKA_PREEDIT_CONVERTED);
            sekka_context_reset(ctx);
            assert_eq!(sekka_context_get_preedit_state(ctx), SEKKA_PREEDIT_EMPTY);
            free_handles(handles);

            // A pending sticky key alone is input.
            let ctx = sekka_context_new();
            assert_eq!(sekka_context_set_sticky_key(ctx, SEMI, 0), 1);
            assert_eq!(state_after(ctx, &[Ev::P(SEMI, 0)]), SEKKA_PREEDIT_INPUT);
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn preedit_state_while_registering_follows_the_innermost_step() {
        // The value while registering a word (documented on the function)
        unsafe {
            let ctx = sekka_context_new();
            run_events(ctx, &hint_keys("Ka^"));
            assert_eq!(
                sekka_context_get_preedit_state(ctx),
                SEKKA_PREEDIT_CONVERTED
            );
            run_events(ctx, &[Ev::P(b'R' as u32, CTRL)]);
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert_eq!(preedit_string(ctx), "");
            assert_eq!(sekka_context_get_preedit_state(ctx), SEKKA_PREEDIT_EMPTY);
            assert_eq!(state_after(ctx, &word_events("Ki")), SEKKA_PREEDIT_INPUT);
            assert_eq!(state_after(ctx, &[Ev::T]), SEKKA_PREEDIT_CONVERTED);
            assert_eq!(state_after(ctx, &[Ev::T]), SEKKA_PREEDIT_CONVERTED);
            assert!(sekka_context_get_page_count(ctx) > 0);
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn new_functions_on_a_null_context_return_their_defaults() {
        unsafe {
            let null = ptr::null_mut();
            assert_eq!(sekka_context_get_preedit_state(null), SEKKA_PREEDIT_EMPTY);
            assert_eq!(sekka_context_get_page_start(null), -1);
            assert_eq!(sekka_context_get_page_candidate_count(null), 0);
            assert_eq!(sekka_context_get_page_count(null), 0);
            assert_eq!(sekka_context_get_current_page(null), -1);
            assert!(sekka_context_get_page_label(null, 0).is_null());
            assert_eq!(sekka_context_next_page(null), 0);
            assert_eq!(sekka_context_prev_page(null), 0);
            assert_eq!(sekka_context_select_page(null, 0), 0);
            assert_eq!(sekka_context_set_sands(null, 1), 0);
            assert_eq!(sekka_context_set_sticky_key(null, SEMI, 0), 0);
            assert_eq!(sekka_context_set_hint_key_with_modifiers(null, SEMI, 0), 0);
            assert_eq!(
                (
                    SEKKA_PREEDIT_EMPTY,
                    SEKKA_PREEDIT_INPUT,
                    SEKKA_PREEDIT_CONVERTED
                ),
                (0, 1, 2)
            );
            // N7: a new context still has no hint key and SandS off.
            let ctx = sekka_context_new();
            assert_eq!((&*ctx).ctx.hint_key(), None);
            assert_eq!((&*ctx).keys.options(), KeyOptions::default());
            sekka_context_free(ctx);
        }
    }

    // === M026: key strings (E9) and release forwards as text (E6) ===

    /// `sekka_key_from_string` on a Rust string: `Some((keysym, modifiers))`
    /// when it returns 1, `None` when it returns 0 (and then checks that
    /// nothing was written)
    fn read_key(text: &str) -> Option<(u32, u32)> {
        let c_text = CString::new(text).unwrap();
        read_key_bytes(c_text.as_ptr())
    }

    fn read_key_bytes(text: *const c_char) -> Option<(u32, u32)> {
        const UNTOUCHED: u32 = 0xDEAD_BEEF;
        let mut keysym = UNTOUCHED;
        let mut modifiers = UNTOUCHED;
        let r = unsafe { sekka_key_from_string(text, &mut keysym, &mut modifiers) };
        if r == 1 {
            Some((keysym, modifiers))
        } else {
            assert_eq!(r, 0);
            assert_eq!((keysym, modifiers), (UNTOUCHED, UNTOUCHED));
            None
        }
    }

    #[test]
    fn e9_reads_keys_written_the_fcitx5_way() {
        assert_eq!(read_key("Control+j"), Some((0x6A, CTRL)));
        assert_eq!(read_key("semicolon"), Some((0x3B, 0)));
        assert_eq!(read_key(";"), Some((0x3B, 0)));
        assert_eq!(read_key("Shift+space"), Some((0x20, SHIFT)));
        assert_eq!(read_key("Return"), Some((0xFF0D, 0)));
        assert_eq!(read_key("BackSpace"), Some((0xFF08, 0)));
        assert_eq!(read_key("F1"), Some((0xFFBE, 0)));
        assert_eq!(read_key("F24"), Some((0xFFD5, 0)));
        assert_eq!(read_key("Prior"), Some((0xFF55, 0)));
        assert_eq!(read_key("Next"), Some((0xFF56, 0)));
        assert_eq!(read_key("yen"), Some((0xA5, 0)));
        assert_eq!(read_key("a"), Some((0x61, 0)));
        assert_eq!(read_key("7"), Some((0x37, 0)));
        assert_eq!(
            read_key("Control+Alt+Shift+Super+a"),
            Some((0x61, CTRL | 0x8 | SHIFT | 0x40))
        );
        assert_eq!(read_key("Alt+F4"), Some((0xFFC1, 0x8)));
        // U and a code point in hex, either case of hex digit.
        assert_eq!(read_key("U3042"), Some((0x0100_3042, 0)));
        assert_eq!(read_key("U30a2"), Some((0x0100_30A2, 0)));
        assert_eq!(read_key("U00E9"), Some((0xE9, 0)));
        // A lone U is the letter.
        assert_eq!(read_key("U"), Some((0x55, 0)));
        // The empty string is "no key".
        assert_eq!(read_key(""), Some((0, 0)));
    }

    #[test]
    fn e9_reading_keeps_the_case_as_written_and_normalizes_to_one_key() {
        // fcitx5's config file writes Control+j; its key capture may write
        // Control+J. Both are read as written, and normalize to the same key.
        let lower = read_key("Control+j").unwrap();
        let upper = read_key("Control+J").unwrap();
        assert_eq!(lower, (0x6A, CTRL));
        assert_eq!(upper, (0x4A, CTRL));
        assert_eq!(
            normalize_key(lower.0, lower.1),
            normalize_key(upper.0, upper.1)
        );
        // Names and modifiers are case-sensitive.
        assert_eq!(read_key("return"), None);
        assert_eq!(read_key("RETURN"), None);
        assert_eq!(read_key("control+j"), None);
        assert_eq!(read_key("CONTROL+j"), None);
        assert_eq!(read_key("Semicolon"), None);
        assert_eq!(read_key("f1"), None);
    }

    #[test]
    fn e9_unreadable_strings_return_0_and_write_nothing() {
        for text in [
            "Control+",
            "+j",
            "Control++",
            "+",
            "Ctrl+j",
            "Hyper+j",
            "Meta+j",
            "Control+Ctrl+j",
            "nosuchkey",
            "Control+nosuchkey",
            "jj",
            "Uxyz",
            "U110000",
            "U0001",
            "U007F",
            " Control+j",
            "Control+j ",
            "Control +j",
        ] {
            assert_eq!(read_key(text), None, "{:?}", text);
        }
        // A control character is not a key.
        assert_eq!(read_key("\t"), None);
        // NULL text or output.
        assert_eq!(read_key_bytes(ptr::null()), None);
        let text = CString::new("Control+j").unwrap();
        let mut value = 7u32;
        unsafe {
            assert_eq!(
                sekka_key_from_string(text.as_ptr(), ptr::null_mut(), &mut value),
                0
            );
            assert_eq!(
                sekka_key_from_string(text.as_ptr(), &mut value, ptr::null_mut()),
                0
            );
        }
        assert_eq!(value, 7);
        // Not UTF-8.
        let bytes = b"Control+\xff\0";
        assert_eq!(read_key_bytes(bytes.as_ptr() as *const c_char), None);
    }

    #[test]
    fn e9_every_keysym_of_the_windows_key_mapping_reads_back_from_its_name() {
        use crate::key_map::key_name;

        // The name of a keysym: a listed name, or the character itself for a
        // letter or a digit.
        fn name_of(keysym: u32) -> String {
            match key_name(keysym) {
                Some(name) => name.to_string(),
                None => {
                    let ch = char::from_u32(keysym).unwrap();
                    assert!(ch.is_ascii_alphanumeric(), "no name for {:#x}", keysym);
                    ch.to_string()
                }
            }
        }

        // The fixed table: every virtual key with no character, left and right.
        let mut fixed = Vec::new();
        for vk in 0..=0xFFu32 {
            for (scan_code, extended) in [(0, false), (0x36, false), (0, true)] {
                if let Some((keysym, _)) = keysym_from_windows_key(vk, scan_code, extended, 0, 0, 0)
                {
                    fixed.push(keysym);
                }
            }
        }
        // VK_BACK through VK_DELETE, F1-F24 and the modifier keys are there.
        assert!(fixed.len() >= 50, "{}", fixed.len());
        // Printable ASCII and Latin-1 (the characters themselves).
        let characters = (0x20..=0x7Eu32).chain(0xA0..=0xFFu32);
        for keysym in fixed.into_iter().chain(characters) {
            let name = name_of(keysym);
            assert_eq!(read_key(&name), Some((keysym, 0)), "{:?}", name);
            let with_ctrl = format!("Control+{}", name);
            assert_eq!(
                read_key(&with_ctrl),
                Some((keysym, CTRL)),
                "{:?}",
                with_ctrl
            );
        }
        // Every printable ASCII character also reads as itself.
        for keysym in 0x21..=0x7Eu32 {
            let ch = char::from_u32(keysym).unwrap().to_string();
            if ch == "+" {
                continue; // `+` joins the modifiers; `plus` names it
            }
            assert_eq!(read_key(&ch), Some((keysym, 0)), "{:?}", ch);
        }
        // Characters beyond Latin-1 are written as U and the code point.
        for ch in ['あ', 'ア', '漢', '€', '😀'] {
            let keysym = keysym_from_windows_key(0xE7, 0, false, ch as u32, 0, 0)
                .unwrap()
                .0;
            let name = format!("U{:04X}", ch as u32);
            assert_eq!(read_key(&name), Some((keysym, 0)), "{:?}", name);
            assert_eq!(read_key(&ch.to_string()), Some((keysym, 0)), "{:?}", ch);
        }
    }

    /// One key event for the E6 tests: (keysym, modifiers, is_release)
    type E6Key = (u32, u32, bool);

    /// What a frontend sees for one key event through `sekka_context_handle_key`
    #[derive(Debug, PartialEq, Clone)]
    struct E6Step {
        query: c_int,
        consumed: c_int,
        forward: c_int,
        output: String,
    }

    fn e6_press(keysym: u32) -> E6Key {
        (keysym, 0, false)
    }

    fn e6_release(keysym: u32) -> E6Key {
        (keysym, 0, true)
    }

    /// Runs `keys` through `sekka_context_handle_key` on a new context with
    /// SandS on, the sticky key `sticky` (0 for none), Space as a trigger key
    /// when `space_trigger`, and the release-forward setting `on`. Each step
    /// asks `sekka_context_query_key` first and checks that its answer agrees
    /// with what the key then does. Returns every step and the final preedit.
    unsafe fn e6_run(
        on: bool,
        sticky: u32,
        space_trigger: bool,
        keys: &[E6Key],
    ) -> (Vec<E6Step>, String) {
        unsafe {
            let ctx = sekka_context_new();
            assert!(!(&*ctx).release_forward_as_text);
            assert_eq!(sekka_context_set_sands(ctx, 1), 1);
            if space_trigger {
                let trigger: [u32; 4] = [0x6A, CTRL, SPACE, 0];
                assert_eq!(sekka_context_set_trigger_keys(ctx, trigger.as_ptr(), 2), 1);
            }
            assert_eq!(sekka_context_set_sticky_key(ctx, sticky, 0), 1);
            assert_eq!(
                sekka_context_set_release_forward_as_text(ctx, on as c_int),
                1
            );
            let mut steps = Vec::new();
            for &(keysym, modifiers, release) in keys {
                let query = sekka_context_query_key(ctx, keysym, modifiers, release as c_int);
                let consumed = sekka_context_handle_key(ctx, keysym, modifiers, release as c_int);
                let forward = sekka_context_take_forward_key(ctx);
                let mut output = String::new();
                while let Some(out) = take_output(ctx) {
                    output.push_str(&out);
                }
                let expected = if consumed == 0 {
                    SEKKA_KEY_PASS
                } else if forward == 1 {
                    SEKKA_KEY_COMMIT_AND_FORWARD
                } else {
                    SEKKA_KEY_EAT
                };
                assert_eq!(
                    query, expected,
                    "query and handle disagree on {:#x}",
                    keysym
                );
                steps.push(E6Step {
                    query,
                    consumed,
                    forward,
                    output,
                });
            }
            let preedit = preedit_string(ctx);
            sekka_context_free(ctx);
            (steps, preedit)
        }
    }

    /// The off result with every release forward replaced by a committed `" "`
    fn e6_forward_as_text(keys: &[E6Key], off: &[E6Step]) -> Vec<E6Step> {
        keys.iter()
            .zip(off)
            .map(|(key, step)| {
                let mut step = step.clone();
                if key.2 && step.forward == 1 {
                    step.forward = 0;
                    step.query = SEKKA_KEY_EAT;
                    step.output.push(' ');
                }
                step
            })
            .collect()
    }

    fn e6_tap() -> Vec<E6Key> {
        vec![e6_press(SPACE), e6_release(SPACE)]
    }

    fn e6_typed(word: &str) -> Vec<E6Key> {
        word.chars().map(|c| e6_press(c as u32)).collect()
    }

    #[test]
    fn e6_off_keeps_the_release_forward_of_a_space_tap() {
        unsafe {
            // N6: a new context is off, and a SandS Space tap still asks for a
            // forward on its release, as fcitx5-sekka expects.
            let (steps, preedit) = e6_run(false, 0, false, &e6_tap());
            assert_eq!(steps[0].consumed, 1);
            assert_eq!(
                steps[1],
                E6Step {
                    query: SEKKA_KEY_COMMIT_AND_FORWARD,
                    consumed: 1,
                    forward: 1,
                    output: String::new(),
                }
            );
            assert_eq!(preedit, "");
            assert_eq!(
                sekka_context_set_release_forward_as_text(ptr::null_mut(), 1),
                0
            );
        }
    }

    #[test]
    fn e6_on_commits_one_space_for_a_tap_even_after_auto_repeat() {
        unsafe {
            let (steps, preedit) = e6_run(true, 0, false, &e6_tap());
            assert_eq!(
                steps[1],
                E6Step {
                    query: SEKKA_KEY_EAT,
                    consumed: 1,
                    forward: 0,
                    output: " ".to_string(),
                }
            );
            assert_eq!(preedit, "");

            // A held Space repeats; the release still gives one space.
            let keys = [
                e6_press(SPACE),
                e6_press(SPACE),
                e6_press(SPACE),
                e6_press(SPACE),
                e6_release(SPACE),
            ];
            let (steps, _) = e6_run(true, 0, false, &keys);
            let all: String = steps.iter().map(|s| s.output.as_str()).collect();
            assert_eq!(all, " ");
            assert!(steps.iter().all(|s| s.forward == 0));

            // Turning it off again restores the forward.
            let ctx = sekka_context_new();
            assert_eq!(sekka_context_set_sands(ctx, 1), 1);
            assert_eq!(sekka_context_set_release_forward_as_text(ctx, 1), 1);
            assert_eq!(sekka_context_set_release_forward_as_text(ctx, 0), 1);
            assert_eq!(sekka_context_handle_key(ctx, SPACE, 0, 0), 1);
            assert_eq!(
                sekka_context_query_key(ctx, SPACE, 0, 1),
                SEKKA_KEY_COMMIT_AND_FORWARD
            );
            assert_eq!(sekka_context_handle_key(ctx, SPACE, 0, 1), 1);
            assert_eq!(sekka_context_take_forward_key(ctx), 1);
            assert_eq!(take_output(ctx), None);
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn e6_a_key_pressed_while_space_is_held_gives_no_space_either_way() {
        unsafe {
            for key in [RETURN, b'1' as u32, b';' as u32, b'.' as u32, 0xFF09] {
                for prefix in ["", "ka"] {
                    let mut keys = e6_typed(prefix);
                    keys.extend([
                        e6_press(SPACE),
                        e6_press(key),
                        e6_release(key),
                        e6_release(SPACE),
                    ]);
                    let off = e6_run(false, 0, false, &keys);
                    let on = e6_run(true, 0, false, &keys);
                    assert_eq!(on, off, "{:#x} after {:?}", key, prefix);
                    // The Space release consumes and neither forwards nor types.
                    let last = off.0.last().unwrap();
                    assert_eq!((last.forward, last.output.as_str()), (0, ""));
                }
            }
        }
    }

    #[test]
    fn e6_a_tap_is_the_off_result_with_the_forward_as_a_space() {
        unsafe {
            // With and without a preedit, with Space as a trigger key, and with
            // a pending sticky key before the tap.
            let cases: Vec<(u32, bool, Vec<E6Key>)> = vec![
                (0, false, e6_tap()),
                (0, false, [e6_typed("ka"), e6_tap()].concat()),
                (0, false, [e6_typed("Kanji"), e6_tap()].concat()),
                (0, true, e6_tap()),
                (0, true, [e6_typed("Kanji"), e6_tap()].concat()),
                (SEMI, false, [vec![e6_press(SEMI)], e6_tap()].concat()),
                (
                    SEMI,
                    false,
                    [e6_typed("ka"), vec![e6_press(SEMI)], e6_tap()].concat(),
                ),
            ];
            let mut forwarded = 0;
            for (sticky, space_trigger, keys) in cases {
                let off = e6_run(false, sticky, space_trigger, &keys);
                let on = e6_run(true, sticky, space_trigger, &keys);
                assert_eq!(on.1, off.1, "preedit for {:?}", keys);
                assert_eq!(on.0, e6_forward_as_text(&keys, &off.0), "{:?}", keys);
                forwarded += off.0.iter().filter(|s| s.forward == 1).count();
            }
            // The cases do include release forwards to replace.
            assert!(forwarded >= 2, "{}", forwarded);
        }
    }

    #[test]
    fn e6_press_forwards_are_unchanged_when_on() {
        unsafe {
            let cases: Vec<(u32, Vec<E6Key>)> = vec![
                // Tab and Enter with a preedit commit and forward.
                (0, [e6_typed("ka"), vec![e6_press(0xFF09)]].concat()),
                (0, [e6_typed("ka"), vec![e6_press(RETURN)]].concat()),
                (0, [e6_typed("ka"), vec![e6_press(0xFF1B)]].concat()),
                // A key the sticky key does not use after it.
                (SEMI, vec![e6_press(SEMI), e6_press(RETURN)]),
                (SEMI, vec![e6_press(SEMI), e6_press(0xFF09)]),
                // The sticky key twice types it once (N8).
                (SEMI, vec![e6_press(SEMI), e6_press(SEMI)]),
                // A key while Space is held and after.
                (
                    0,
                    [e6_typed("ka"), vec![e6_press(SPACE), e6_press(RETURN)]].concat(),
                ),
            ];
            for (sticky, keys) in cases {
                let off = e6_run(false, sticky, false, &keys);
                let on = e6_run(true, sticky, false, &keys);
                assert_eq!(on, off, "{:?}", keys);
            }
            // The press forwards are really there.
            let (steps, _) = e6_run(
                true,
                0,
                false,
                &[e6_typed("ka"), vec![e6_press(RETURN)]].concat(),
            );
            assert_eq!(steps[2].query, SEKKA_KEY_COMMIT_AND_FORWARD);
            assert_eq!(steps[2].forward, 1);
            // The second press of the sticky key types it once (into the
            // romaji, as with an ordinary `;`).
            let (steps, preedit) = e6_run(true, SEMI, false, &[e6_press(SEMI), e6_press(SEMI)]);
            let typed: String = steps.iter().map(|s| s.output.as_str()).collect();
            assert_eq!(format!("{}{}", typed, preedit), ";");
            assert_eq!(steps[1].query, SEKKA_KEY_EAT);
        }
    }

    // --- Symbol rules: the keys they buffer after a lone `z` --------------------

    /// Presses each character of `word` and then runs `tail`
    unsafe fn run_word_then(ctx: *mut SekkaContextFfi, word: &str, tail: &[Ev]) -> Outcome {
        let mut events = word_events(word);
        events.extend_from_slice(tail);
        unsafe { run_events(ctx, &events) }
    }

    /// A fresh context's outcome for `word` followed by `tail`
    unsafe fn fresh_run(word: &str, tail: &[Ev]) -> Outcome {
        unsafe {
            let ctx = sekka_context_new();
            let out = run_word_then(ctx, word, tail);
            sekka_context_free(ctx);
            out
        }
    }

    #[test]
    fn is_symbol_rule_key_accepts_exactly_the_six_symbols() {
        for ch in ['(', ')', '{', '}', '*', '/'] {
            assert!(is_symbol_rule_key(ch as u32), "{:?}", ch);
            assert!(!is_romaji_char(ch as u32), "{:?}", ch);
        }
        for ch in ['+', '=', '`', '>', ' ', 'a', ';', '<', '.'] {
            assert!(!is_symbol_rule_key(ch as u32), "{:?}", ch);
        }
    }

    #[test]
    fn each_symbol_rule_converts_through_the_c_abi() {
        unsafe {
            for (word, symbol) in [
                ("z.", "…"),
                ("z,", "‥"),
                ("z-", "〜"),
                ("zk", "↑"),
                ("z/", "・"),
                ("z(", "（"),
                ("z)", "）"),
                ("z{", "【"),
                ("z}", "】"),
                ("z*", "※"),
                ("[", "「"),
                ("]", "」"),
                ("c1", "①"),
                ("c0", "⑩"),
            ] {
                let ctx = sekka_context_new();
                let out = run_word_then(ctx, word, &[Ev::T]);
                assert!(
                    out.consumed.iter().all(|&c| c == 1),
                    "{}: {:?}",
                    word,
                    out.consumed
                );
                assert_eq!(out.output, "", "{}", word);
                assert_eq!(out.preedit, symbol, "{}", word);
                let next = run_events(ctx, &[Ev::P(b'a' as u32, 0)]);
                assert_eq!(next.output, symbol, "{}: the next key commits it", word);
                sekka_context_free(ctx);
            }
        }
    }

    /// The corner brackets: `[` Ctrl-J, a word, Ctrl-J, `]` Ctrl-J commits the
    /// word in 「」 (each piece is committed by the next key, as usual); a `[`
    /// or `]` with anything else around it and no Ctrl-J stays ASCII.
    #[test]
    fn lone_brackets_convert_to_corner_brackets_around_a_word() {
        unsafe {
            let ctx = sekka_context_new();
            let mut events = word_events("[");
            events.push(Ev::T);
            events.extend(word_events("ka"));
            events.push(Ev::T);
            events.extend(word_events("]"));
            events.push(Ev::T);
            events.push(Ev::P(0xFF0D, 0));
            let out = run_events(ctx, &events);
            assert_eq!(out.output, "「か」");
            sekka_context_free(ctx);

            let ctx = sekka_context_new();
            let out = run_word_then(ctx, "[ka]", &[Ev::P(0xFF0D, 0)]);
            assert_eq!(out.output, "[ka]");
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn the_six_symbols_keep_d158_and_d220_anywhere_but_after_a_lone_z() {
        unsafe {
            // Alone: committed at once (D-158), `/` reaches the application.
            for ch in ['(', ')', '{', '}', '*'] {
                let out = fresh_run("", &[Ev::P(ch as u32, 0)]);
                assert_eq!(out.consumed, [0], "{:?}: nothing to commit", ch);
                assert_eq!(out.preedit, "", "{:?}", ch);
            }
            let out = fresh_run("", &[Ev::P(b'/' as u32, 0)]);
            assert_eq!(out.consumed, [0]);

            // After other romaji: committed with it (D-158) or the separator (D-220).
            let out = fresh_run("xz(", &[]);
            assert_eq!(out.output, "xz(");
            assert_eq!(out.preedit, "");
            let out = fresh_run("Z(", &[]);
            assert_eq!(out.output, "Z(", "an uppercase Z is not a rule");
            let out = fresh_run("ka/", &[]);
            assert_eq!((out.output.as_str(), out.preedit.as_str()), ("ka", "/"));
            let out = fresh_run("jazz/", &[]);
            assert_eq!((out.output.as_str(), out.preedit.as_str()), ("jazz", "/"));
            let out = fresh_run("Z/", &[]);
            assert_eq!((out.output.as_str(), out.preedit.as_str()), ("Z", "/"));
        }
    }

    #[test]
    fn a_rule_after_the_slash_separator_converts() {
        unsafe {
            for (word, symbol) in [("ka/z(", "（"), ("ka/z.", "…"), ("ka/z/", "・")] {
                let out = fresh_run(word, &[Ev::T]);
                assert_eq!(
                    out.output, "ka",
                    "{}: the left side is committed as typed",
                    word
                );
                assert_eq!(out.preedit, symbol, "{}", word);
            }
            // With `(` as the hint key, the `(` keeps D-158: the held `/` and the
            // `z` are committed with it.
            let ctx = sekka_context_new();
            assert_eq!(sekka_context_set_hint_key(ctx, b'(' as u32), 1);
            let out = run_word_then(ctx, "ka/z(", &[]);
            assert_eq!(out.output, "ka/z(");
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_paren_before_a_word_behaves_as_on_master() {
        unsafe {
            let out = run_with_kanji_dict(OFF, &[Ev::P(b'(' as u32, 0)]);
            assert_eq!(out.consumed, [0], "`(` alone reaches the application");
            let mut events = word_events("(Kanji");
            events.push(Ev::T);
            let out = run_with_kanji_dict(OFF, &events);
            assert_eq!(out.consumed[0], 0, "`(` reaches the application (D-158)");
            assert_eq!(out.output, "");
            assert_eq!(out.preedit, "漢字", "`Kanji` converts on its own");
        }
    }

    #[test]
    fn a_hint_or_sticky_key_among_the_six_keeps_its_handling() {
        unsafe {
            // With `(` as the hint key, `z(` is committed as typed (D-158).
            let ctx = sekka_context_new();
            assert_eq!(sekka_context_set_hint_key(ctx, b'(' as u32), 1);
            let out = run_word_then(ctx, "z(", &[]);
            assert_eq!(out.output, "z(");
            sekka_context_free(ctx);

            // The other keys still start a rule.
            let ctx = sekka_context_new();
            assert_eq!(sekka_context_set_hint_key(ctx, b'(' as u32), 1);
            let out = run_word_then(ctx, "z)", &[Ev::T]);
            assert_eq!(out.preedit, "）");
            sekka_context_free(ctx);

            // With `*` as the sticky shift key, `z` `*` `*` types `*` (sticky twice)
            // and it is committed with the `z` as before.
            let ctx = sekka_context_new();
            assert_eq!(sekka_context_set_key_options(ctx, 0, b'*' as u32, 0), 1);
            let out = run_word_then(ctx, "z**", &[]);
            assert_eq!(out.output, "z*");
            assert_eq!(out.preedit, "");
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn query_matches_production_for_the_symbol_rule_keys() {
        unsafe {
            for (word, key) in [
                ("z", b'/'),
                ("", b'/'),
                ("ka", b'/'),
                ("", b'('),
                ("z", b'*'),
                ("xz", b'('),
            ] {
                let ctx = sekka_context_new();
                run_word_then(ctx, word, &[]);
                let query = sekka_context_query_key(ctx, key as u32, 0, 0);
                let consumed = sekka_context_handle_key(ctx, key as u32, 0, 0);
                let forwarded = sekka_context_take_forward_key(ctx);
                let expected = if consumed == 0 {
                    SEKKA_KEY_PASS
                } else if forwarded != 0 {
                    SEKKA_KEY_COMMIT_AND_FORWARD
                } else {
                    SEKKA_KEY_EAT
                };
                assert_eq!(query, expected, "{:?} then {:?}", word, key as char);
                sekka_context_free(ctx);
            }
        }
    }

    // === Selection keys with symbols (`sekka_context_set_selection_keys_v2`) ===

    /// A context on the 12 words of かんじ with the given selection keys (v2)
    unsafe fn paging_context_with_keys(keys: &CStr) -> RealDictHandles {
        unsafe {
            let handles = context_with_real_dicts(&paging_dict_entries());
            assert_eq!(
                sekka_context_set_selection_keys_v2(handles.ctx, keys.as_ptr()),
                1,
                "{:?}",
                keys
            );
            handles
        }
    }

    #[test]
    fn set_selection_keys_v2_accepts_symbols_and_rejects_the_rest() {
        unsafe {
            assert_eq!(
                sekka_context_set_selection_keys_v2(ptr::null_mut(), c"asdfjkl;".as_ptr()),
                0
            );
            let ctx = sekka_context_new();
            assert_eq!(sekka_context_set_selection_keys_v2(ctx, ptr::null()), 0);
            for (accepted, expected) in [
                (c"asdfjkl;", "asdfjkl;"),
                (c"aoeuhtns", "aoeuhtns"),
                (c"1234567890", "1234567890"),
                (c"asdfjkl", "asdfjkl"),
                (c";:,./", ";:,./"),
                (c"!\"#$%&'()*", "!\"#$%&'()*"),
            ] {
                assert_eq!(
                    sekka_context_set_selection_keys_v2(ctx, accepted.as_ptr()),
                    1,
                    "{:?}",
                    accepted
                );
                let keys: String = (&*ctx).ctx.selection_keys().iter().collect();
                assert_eq!(keys, expected);
            }
            assert_eq!(
                sekka_context_set_selection_keys_v2(ctx, c"aoeuhtns".as_ptr()),
                1
            );
            for rejected in [
                c"",
                c"Asdf",
                c"asdF",
                c"as df",
                c" ",
                c"asda",
                c";;",
                c"abcdefghij;",
                c"12345678901",
                c"as\td",
                c"a\x7f",
                c"\xe3\x81\x82",
                c"a\xe9",
            ] {
                assert_eq!(
                    sekka_context_set_selection_keys_v2(ctx, rejected.as_ptr()),
                    0,
                    "{:?}",
                    rejected
                );
                let keys: String = (&*ctx).ctx.selection_keys().iter().collect();
                assert_eq!(keys, "aoeuhtns", "{:?}", rejected);
            }
            // The older function still rejects symbols.
            assert_eq!(
                sekka_context_set_selection_keys(ctx, c"asdfjkl;".as_ptr()),
                0
            );
            // Nothing else changes: the romaji typed so far stays.
            sekka_context_process_key_event(ctx, b'K' as u32, 0, 0);
            assert_eq!(sekka_context_set_selection_keys_v2(ctx, c"as;".as_ptr()), 1);
            assert_eq!(preedit_string(ctx), "K");
            sekka_context_free(ctx);
        }
    }

    #[test]
    fn a_symbol_selection_key_commits_the_candidate_at_its_position() {
        unsafe {
            let handles = paging_context_with_keys(c"asdfjkl;");
            let ctx = handles.ctx;
            let candidates = open_kanji_window(ctx);
            assert_eq!(sekka_context_get_page_candidate_count(ctx), 8);
            let out = run_events(ctx, &[Ev::P(SEMI, 0)]);
            assert_eq!(out.consumed, vec![1]);
            assert_eq!(out.forwarded, vec![0]);
            assert_eq!(out.output, candidates[7]);
            assert_eq!(out.preedit, "");
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);

            // The labels and the page size follow the keys, in their order.
            let handles2 = paging_context_with_keys(c"aoeuhtns");
            let candidates = open_kanji_window(handles2.ctx);
            assert_eq!(sekka_context_get_page_candidate_count(handles2.ctx), 8);
            let out = run_events(handles2.ctx, &[Ev::P(b'u' as u32, 0)]);
            assert_eq!(out.output, candidates[3]);
            free_handles(handles2);
            free_handles(handles);
        }
    }

    #[test]
    fn a_symbol_typed_with_shift_picks_a_candidate() {
        // A Shift-typed symbol arrives as its own keysym, with or without the
        // Shift bit; both pick the candidate. With sticky shift on (so the
        // press takes the path before SandS and sticky shift) the result is
        // the same.
        unsafe {
            for options in [OFF, STICKY, BOTH] {
                for modifiers in [SHIFT, 0] {
                    let handles = paging_context_with_keys(c"asdfjkl:");
                    let ctx = handles.ctx;
                    let (sands, sticky, trigger) = options;
                    assert_eq!(
                        sekka_context_set_key_options(ctx, sands, sticky, trigger),
                        1
                    );
                    let candidates = open_kanji_window(ctx);
                    let out = run_events(ctx, &[Ev::P(b':' as u32, modifiers)]);
                    assert_eq!(out.consumed, vec![1]);
                    assert_eq!(out.forwarded, vec![0]);
                    assert_eq!(out.output, candidates[7], "{:?} {:#x}", options, modifiers);
                    free_handles(handles);
                }
            }
        }
    }

    #[test]
    fn a_selection_key_equal_to_the_hint_key_selects_only_in_the_window() {
        unsafe {
            // In the candidate window: the selection key comes before the hint.
            let handles = paging_context_with_keys(c"asdfjkl;");
            let ctx = handles.ctx;
            assert_eq!(sekka_context_set_hint_key(ctx, SEMI), 1);
            let candidates = open_kanji_window(ctx);
            let out = run_events(ctx, &[Ev::P(SEMI, 0)]);
            assert_eq!(out.consumed, vec![1]);
            assert_eq!(out.output, candidates[7]);
            assert_eq!(out.preedit, "");
            assert!(!(&*ctx).ctx.is_typing_hint_after_conversion());

            // On the staged first candidate: the hint key starts a hint, as before.
            let out = run_events(ctx, &[Ev::P(b'K' as u32, 0)]);
            assert_eq!(out.consumed, vec![1]);
            run_events(ctx, &hint_keys("anji^"));
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);
            let out = run_events(ctx, &[Ev::P(SEMI, 0)]);
            assert_eq!(out.consumed, vec![1]);
            assert_eq!(out.output, "");
            assert_eq!(out.preedit, "Kanji;");
            free_handles(handles);
        }
    }

    #[test]
    fn a_selection_key_equal_to_the_sticky_key_selects_only_in_the_window() {
        unsafe {
            let handles = paging_context_with_keys(c"asdfjkl;");
            let ctx = handles.ctx;
            assert_eq!(sekka_context_set_key_options(ctx, 0, SEMI, 0), 1);
            let candidates = open_kanji_window(ctx);
            let out = run_events(ctx, &[Ev::P(SEMI, 0)]);
            assert_eq!(out.consumed, vec![1]);
            assert_eq!(out.forwarded, vec![0]);
            assert_eq!(out.output, candidates[7]);
            assert_eq!(out.preedit, "");
            assert_eq!((&*ctx).keys.pending_sticky_char(), None);

            // Outside the window the key is sticky shift, as before.
            let out = run_events(ctx, &[Ev::P(SEMI, 0)]);
            assert_eq!(out.consumed, vec![1]);
            assert_eq!(out.preedit, ";");
            let out = run_events(ctx, &[Ev::P(b'k' as u32, 0)]);
            assert_eq!(out.preedit, "K");
            sekka_context_reset(ctx);

            // A sticky key already pending in the window (the key became a
            // selection key while pending) is dropped, and the key selects.
            assert_eq!(
                sekka_context_set_selection_keys_v2(ctx, c"asdfjkl".as_ptr()),
                1
            );
            let candidates = open_kanji_window(ctx);
            let out = run_events(ctx, &[Ev::P(SEMI, 0)]);
            assert_eq!(out.consumed, vec![1]);
            assert_eq!((&*ctx).keys.pending_sticky_char(), Some(';'));
            assert_eq!(
                sekka_context_set_selection_keys_v2(ctx, c"asdfjkl;".as_ptr()),
                1
            );
            let out = run_events(ctx, &[Ev::P(SEMI, 0)]);
            assert_eq!(out.consumed, vec![1]);
            assert_eq!(out.output, candidates[7]);
            assert_eq!(out.preedit, "");
            assert_eq!((&*ctx).keys.pending_sticky_char(), None);
            free_handles(handles);
        }
    }

    #[test]
    fn a_pending_sticky_key_or_held_space_and_a_symbol_selection_key() {
        unsafe {
            // A pending sticky key (not a selection key) is dropped by a symbol
            // selection key, which selects.
            let handles = paging_context_with_keys(c"asdfjkl,");
            let ctx = handles.ctx;
            assert_eq!(sekka_context_set_key_options(ctx, 1, SEMI, 0), 1);
            let candidates = open_kanji_window(ctx);
            let out = run_events(ctx, &[Ev::P(SEMI, 0), Ev::P(b',' as u32, 0)]);
            assert_eq!(out.consumed, vec![1, 1]);
            assert_eq!(out.forwarded, vec![0, 0]);
            assert_eq!(out.output, candidates[7]);
            assert_eq!(out.preedit, "");
            assert_eq!((&*ctx).keys.pending_sticky_char(), None);

            // A letter selection key after a pending sticky key is uppercase, as
            // Shift + that letter: the selected candidate is confirmed and the
            // letter starts new romaji.
            let candidates = open_kanji_window(ctx);
            let out = run_events(ctx, &[Ev::P(SEMI, 0), Ev::P(b'a' as u32, 0)]);
            assert_eq!(out.output, candidates[0]);
            assert_eq!(out.preedit, "A");
            sekka_context_reset(ctx);

            // A held SandS Space: a symbol selection key selects and the Space
            // release then types nothing.
            let candidates = open_kanji_window(ctx);
            let out = run_events(ctx, &[Ev::P(SPACE, 0), Ev::P(b',' as u32, 0), Ev::R(SPACE)]);
            assert_eq!(out.consumed, vec![1, 1, 1]);
            assert_eq!(out.forwarded, vec![0, 0, 0]);
            assert_eq!(out.output, candidates[7]);
            assert_eq!(out.preedit, "");

            // A held SandS Space and a letter selection key: uppercase, as before.
            let candidates = open_kanji_window(ctx);
            let out = run_events(ctx, &[Ev::P(SPACE, 0), Ev::P(b'a' as u32, 0), Ev::R(SPACE)]);
            assert_eq!(out.output, candidates[0]);
            assert_eq!(out.preedit, "A");
            free_handles(handles);
        }
    }

    #[test]
    fn a_symbol_selection_key_equal_to_the_sticky_key_selects_in_the_registration_window() {
        unsafe {
            let handles = context_with_real_dicts(&paging_dict_entries());
            let ctx = handles.ctx;
            assert_eq!(sekka_context_set_key_options(ctx, 0, SEMI, 0), 1);
            run_events(ctx, &hint_keys("Kanji^"));
            assert_eq!(
                sekka_context_process_key_event(ctx, b'r' as u32, CTRL, 0),
                1
            );
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert_eq!(
                sekka_context_set_selection_keys_v2(ctx, c"asdfjkl;".as_ptr()),
                1
            );
            let candidates = open_kanji_window(ctx);
            let out = run_events(ctx, &[Ev::P(SEMI, 0)]);
            assert_eq!(out.consumed, vec![1]);
            assert_eq!(out.forwarded, vec![0]);
            assert_eq!(out.output, "");
            assert_eq!(out.preedit, candidates[7]);
            assert_eq!(sekka_context_is_registering(ctx), 1);
            assert_eq!(sekka_context_get_candidate_count(ctx), 0);
            assert_eq!((&*ctx).keys.pending_sticky_char(), None);
            let out = run_events(ctx, &[Ev::P(RETURN, 0)]);
            assert_eq!(out.output, candidates[7]);
            assert_eq!(sekka_context_is_registering(ctx), 0);
            free_handles(handles);
        }
    }

    #[test]
    fn symbol_selection_keys_change_nothing_outside_the_window() {
        unsafe {
            let cases: [(&str, &[Ev]); 6] = [
                ("ka,", &[]),
                ("ka.", &[]),
                ("z.", &[Ev::T]),
                ("z,", &[Ev::T]),
                ("ka/", &[]),
                ("/", &[]),
            ];
            for (word, tail) in cases {
                let expected = fresh_run(word, tail);
                let ctx = sekka_context_new();
                assert_eq!(
                    sekka_context_set_selection_keys_v2(ctx, c"asdf,./;".as_ptr()),
                    1
                );
                let out = run_word_then(ctx, word, tail);
                assert_eq!(out, expected, "{}", word);
                sekka_context_free(ctx);
            }
            // The staged first candidate (no window): `,` and `.` do what they
            // did with the default keys.
            for tail in ["Kanji^,", "Kanji^.", "Kanji^;"] {
                let outcomes: Vec<Outcome> = [c"asdfjkl", c"asdf,./;"]
                    .iter()
                    .map(|keys| {
                        let handles = paging_context_with_keys(keys);
                        let out = run_events(handles.ctx, &hint_keys(tail));
                        free_handles(handles);
                        out
                    })
                    .collect();
                assert_eq!(outcomes[0], outcomes[1], "{}", tail);
                assert!(outcomes[0].output.starts_with("漢字"), "{:?}", outcomes[0]);
            }
        }
    }

    // === #9: deleting a dictionary entry with Ctrl-X ===

    const CTRL_X: Ev = Ev::P(b'X' as u32, CTRL);

    /// The line about deleting an entry, as a frontend reads it
    unsafe fn purge_prompt_of(ctx: *mut SekkaContextFfi) -> String {
        unsafe {
            let p = sekka_context_get_purge_prompt(ctx);
            assert!(!p.is_null());
            let text = CStr::from_ptr(p).to_str().unwrap().to_string();
            sekka_free_string(p);
            text
        }
    }

    /// A master dictionary with three words for かんじ and an empty user dictionary
    unsafe fn purge_context() -> RealDictHandles {
        unsafe {
            let words = |list: &[&str]| list.iter().map(|w| DictEntry::new(*w)).collect();
            context_with_real_dicts(&[("かんじ", words(&["漢字", "感じ", "幹事"]))])
        }
    }

    /// The words the user dictionary hides under `reading`
    unsafe fn hidden_in_user_dict(handles: &RealDictHandles, reading: &str) -> Vec<String> {
        unsafe { (&*handles.user_dict).dict.hidden_words(reading).unwrap() }
    }

    /// #9: Ctrl-X on the staged first candidate asks about it, Enter deletes it
    /// (a master word is hidden), the next candidate is staged, nothing is
    /// committed or forwarded, and the notice stays until the next key.
    #[test]
    fn ctrl_x_on_the_staged_candidate_asks_and_enter_hides_the_master_word() {
        unsafe {
            let handles = purge_context();
            let ctx = handles.ctx;
            let mut events = word_events("Kanji");
            events.push(Ev::T);
            run_events(ctx, &events);
            assert_eq!(preedit_string(ctx), "漢字");

            let asked = run_events(ctx, &[CTRL_X]);
            assert_eq!(asked.consumed, vec![1]);
            assert_eq!(asked.forwarded, vec![0]);
            assert_eq!(asked.preedit, "漢字");
            assert_eq!(
                purge_prompt_of(ctx),
                "削除 漢字（かんじ）を辞書から消す？（Enter: 消す／Esc: やめる）"
            );

            let deleted = run_events(ctx, &[Ev::P(RETURN, 0)]);
            assert_eq!(deleted.consumed, vec![1]);
            assert_eq!(deleted.forwarded, vec![0]);
            assert_eq!(deleted.output, "");
            assert_eq!(deleted.preedit, "感じ");
            assert_eq!(purge_prompt_of(ctx), "削除 漢字（かんじ）を辞書から消した");
            assert_eq!(hidden_in_user_dict(&handles, "かんじ"), vec!["漢字"]);

            // The next key clears the notice and commits the staged candidate as usual.
            let next = run_events(ctx, &[Ev::P(b' ' as u32, 0)]);
            assert_eq!(next.output, "感じ ");
            assert_eq!(purge_prompt_of(ctx), "");

            // From now on the word is not a candidate of かんじ.
            let mut events = word_events("Kanji");
            events.push(Ev::T);
            events.push(Ev::T);
            run_events(ctx, &events);
            let window = window_candidates(ctx);
            assert!(!window.contains(&"漢字".to_string()), "{window:?}");
            assert_eq!(window[0], "感じ", "{window:?}");
            free_handles(handles);
        }
    }

    /// #9: in the candidate window Ctrl-X waits for a selection key, Esc keeps
    /// the candidate, and a selection key then Enter deletes the candidate at
    /// that position; the window stays open on the same page.
    #[test]
    fn ctrl_x_then_a_selection_key_deletes_that_candidate_of_the_window() {
        unsafe {
            let handles = purge_context();
            let ctx = handles.ctx;
            let mut events = word_events("Kanji");
            events.push(Ev::T);
            events.push(Ev::T);
            run_events(ctx, &events);
            assert_eq!(&window_candidates(ctx)[..3], ["漢字", "感じ", "幹事"]);

            run_events(ctx, &[CTRL_X]);
            assert_eq!(
                purge_prompt_of(ctx),
                "削除 消す候補のキーを押す（Esc: やめる）"
            );
            // A key that is not a selection key changes nothing.
            let ignored = run_events(ctx, &[Ev::P(b'q' as u32, 0)]);
            assert_eq!(ignored.consumed, vec![1]);
            assert_eq!(ignored.output, "");
            assert_eq!(
                purge_prompt_of(ctx),
                "削除 消す候補のキーを押す（Esc: やめる）"
            );

            // `d` is the third label: 幹事.
            run_events(ctx, &[Ev::P(b'd' as u32, 0)]);
            assert_eq!(
                purge_prompt_of(ctx),
                "削除 幹事（かんじ）を辞書から消す？（Enter: 消す／Esc: やめる）"
            );
            let kept = run_events(ctx, &[Ev::P(ESCAPE, 0)]);
            assert_eq!(kept.output, "");
            assert_eq!(purge_prompt_of(ctx), "");
            assert_eq!((&*ctx).ctx.state(), ConversionState::Selecting);
            assert_eq!(&window_candidates(ctx)[..3], ["漢字", "感じ", "幹事"]);
            assert!(hidden_in_user_dict(&handles, "かんじ").is_empty());

            run_events(ctx, &[CTRL_X, Ev::P(b'd' as u32, 0), Ev::P(RETURN, 0)]);
            assert_eq!(purge_prompt_of(ctx), "削除 幹事（かんじ）を辞書から消した");
            assert_eq!((&*ctx).ctx.state(), ConversionState::Selecting);
            let window = window_candidates(ctx);
            assert_eq!(&window[..2], ["漢字", "感じ"]);
            assert!(!window.contains(&"幹事".to_string()), "{window:?}");
            assert_eq!(sekka_context_get_candidate_index(ctx), 0);
            assert_eq!(hidden_in_user_dict(&handles, "かんじ"), vec!["幹事"]);

            // The window works on as before: `s` commits 感じ.
            let picked = run_events(ctx, &[Ev::P(b's' as u32, 0)]);
            assert_eq!(picked.output, "感じ");
            free_handles(handles);
        }
    }

    /// #9: a generated candidate (hiragana here) is not asked about; a notice
    /// says it is not a dictionary word, and the next key works as usual.
    #[test]
    fn ctrl_x_on_a_generated_candidate_only_leaves_a_notice() {
        unsafe {
            let handles = purge_context();
            let ctx = handles.ctx;
            let mut events = word_events("Kanji");
            events.push(Ev::T);
            events.push(Ev::P(b'U' as u32, CTRL));
            run_events(ctx, &events);
            assert_eq!(preedit_string(ctx), "かんじ");

            let refused = run_events(ctx, &[CTRL_X]);
            assert_eq!(refused.consumed, vec![1]);
            assert_eq!(
                purge_prompt_of(ctx),
                "削除 かんじは辞書の語ではないので消せない"
            );
            assert!(!(&*ctx).ctx.is_purging());
            let next = run_events(ctx, &[Ev::P(RETURN, 0)]);
            assert_eq!(next.output, "かんじ");
            assert_eq!(purge_prompt_of(ctx), "");
            free_handles(handles);
        }
    }

    /// #9: with nothing staged Ctrl-X keeps its usual handling: with nothing
    /// typed it is not consumed, and with romaji typed the romaji is committed
    /// as it is and the key forwarded (D-03).
    #[test]
    fn ctrl_x_with_nothing_staged_keeps_its_usual_handling() {
        unsafe {
            let handles = purge_context();
            let ctx = handles.ctx;
            let empty = run_events(ctx, &[CTRL_X]);
            assert_eq!(empty.consumed, vec![0]);
            let mut events = word_events("ka");
            events.push(CTRL_X);
            let typed = run_events(ctx, &events);
            assert_eq!(typed.output, "ka");
            assert_eq!(typed.forwarded.last(), Some(&1));
            assert_eq!(purge_prompt_of(ctx), "");
            free_handles(handles);
        }
    }

    /// #9: while picking, Ctrl-N and the trigger move the page and a selection
    /// key then names a candidate of that page; while asking, the trigger and
    /// other keys change nothing.
    #[test]
    fn picking_moves_pages_and_asking_ignores_other_keys() {
        unsafe {
            let words: Vec<DictEntry> = ["一", "二", "三", "四", "五", "六", "七", "八", "九"]
                .iter()
                .map(|w| DictEntry::new(*w))
                .collect();
            let handles = context_with_real_dicts(&[("かず", words)]);
            let ctx = handles.ctx;
            let mut events = word_events("Kazu");
            events.push(Ev::T);
            events.push(Ev::T);
            run_events(ctx, &events);

            run_events(
                ctx,
                &[CTRL_X, Ev::P(b'N' as u32, CTRL), Ev::P(b'a' as u32, 0)],
            );
            assert_eq!(
                purge_prompt_of(ctx),
                "削除 八（かず）を辞書から消す？（Enter: 消す／Esc: やめる）"
            );
            let ignored = run_events(
                ctx,
                &[Ev::T, Ev::P(b'a' as u32, 0), Ev::P(b'J' as u32, CTRL)],
            );
            assert_eq!(ignored.consumed, vec![1, 1, 1]);
            assert_eq!(ignored.output, "");
            assert_eq!(
                purge_prompt_of(ctx),
                "削除 八（かず）を辞書から消す？（Enter: 消す／Esc: やめる）"
            );
            run_events(ctx, &[Ev::P(b'G' as u32, CTRL)]);
            assert_eq!(purge_prompt_of(ctx), "");
            assert_eq!((&*ctx).ctx.state(), ConversionState::Selecting);
            free_handles(handles);
        }
    }

    /// #9: while registering a word Ctrl-X is consumed and changes nothing,
    /// in a step's candidate window too.
    #[test]
    fn ctrl_x_does_nothing_while_registering() {
        unsafe {
            let handles = purge_context();
            let ctx = handles.ctx;
            let mut events = word_events("Kanji");
            events.push(Ev::T);
            events.push(Ev::P(b'R' as u32, CTRL));
            events.extend(word_events("Kanji"));
            events.push(Ev::T);
            events.push(Ev::T);
            run_events(ctx, &events);
            assert_eq!(sekka_context_is_registering(ctx), 1);
            let pressed = run_events(ctx, &[CTRL_X, Ev::P(b'a' as u32, 0)]);
            assert_eq!(pressed.consumed, vec![1, 1]);
            assert_eq!(purge_prompt_of(ctx), "");
            assert!(!(&*ctx).ctx.is_purging());
            assert!(hidden_in_user_dict(&handles, "かんじ").is_empty());
            free_handles(handles);
        }
    }

    /// #9: asking the TSF test stage about Enter while a deletion is asked
    /// about deletes nothing (the query runs on a fork that never writes).
    #[test]
    fn querying_enter_while_asking_deletes_nothing() {
        unsafe {
            let handles = purge_context();
            let ctx = handles.ctx;
            let mut events = word_events("Kanji");
            events.push(Ev::T);
            events.push(CTRL_X);
            run_events(ctx, &events);
            assert_eq!(sekka_context_query_key(ctx, RETURN, 0, 0), SEKKA_KEY_EAT);
            assert!(hidden_in_user_dict(&handles, "かんじ").is_empty());
            assert!((&*ctx).ctx.is_purging());
            free_handles(handles);
        }
    }
}

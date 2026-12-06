// SPDX-FileCopyrightText: 2026 yuta <yusabo90002@gmail.com>
//
// SPDX-License-Identifier: GPL-3.0-or-later

//! Narrowing the candidates with a hint (M012, ddskk's skk-hint)
//!
//! `Kandou;aida` + Ctrl-J converts `Kandou` and keeps only the candidates that
//! share at least one character with a candidate of the hint reading `aida`
//! (exact headword match only). The pure parts live here: splitting the romaji at
//! the hint key, deciding whether the part before it can take a hint, and the
//! narrowing itself. `SekkaContext` does the dictionary lookups.

use std::collections::HashSet;

use crate::candidate::Candidate;
use crate::conversion::{analyze_input, classify_input_shape, InputShape};
use crate::romaji::romaji_to_kana;

/// Splits `romaji` at the first `key`
///
/// Returns the body (before the key) and the hint (everything after it, further
/// keys included), or `None` when `romaji` has no `key`.
pub fn split_hint(romaji: &str, key: char) -> Option<(&str, &str)> {
    romaji
        .find(key)
        .map(|at| (&romaji[..at], &romaji[at + key.len_utf8()..]))
}

/// Whether `body` can take a hint
///
/// Only an uppercase-headed (`CaseBased`) body with no okurigana whose kana
/// reading has at least one kana character qualifies: `Kandou` does, while
/// `kandou`, `OkonaU`, `kanJi`, `12` and `K` do not.
pub fn is_hint_body(body: &str) -> bool {
    classify_input_shape(body) == InputShape::CaseBased
        && analyze_input(body).okuri_position.is_none()
        && !romaji_to_kana(body).is_ascii()
}

/// Whether the romaji a word was converted from can take a hint after Ctrl-J
/// (M021)
///
/// A held `/` is dropped, and when `raw_romaji` already has a hint key only the
/// part before it counts, so this is the body a hint would apply to after
/// `key` is appended.
pub fn takes_hint_after_conversion(raw_romaji: &str, key: char) -> bool {
    let typed = raw_romaji.strip_prefix('/').unwrap_or(raw_romaji);
    let body = split_hint(typed, key).map_or(typed, |(body, _)| body);
    is_hint_body(body)
}

/// The kana reading of a hint, which ignores the case of the romaji
pub fn hint_reading(hint: &str) -> String {
    romaji_to_kana(&hint.to_ascii_lowercase())
}

/// Every character of every hint candidate's display string (kana included)
pub fn hint_chars(hint_candidates: &[Candidate]) -> HashSet<char> {
    hint_candidates
        .iter()
        .flat_map(|c| c.display.chars())
        .collect()
}

/// Keeps, in their order, the candidates whose display string has at least one
/// character of `chars`
pub fn narrow(candidates: &[Candidate], chars: &HashSet<char>) -> Vec<Candidate> {
    candidates
        .iter()
        .filter(|c| c.display.chars().any(|ch| chars.contains(&ch)))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candidate::CandidateKind;

    fn cand(display: &str) -> Candidate {
        Candidate {
            display: display.to_string(),
            reading: String::new(),
            kind: CandidateKind::Kanji,
            score: 1.0,
            last_selected: 0,
            tier: 0,
            learn_pair: None,
        }
    }

    #[test]
    fn split_hint_uses_the_first_key() {
        assert_eq!(split_hint("Kandou;aida", ';'), Some(("Kandou", "aida")));
        assert_eq!(split_hint("Kandou;ai;da", ';'), Some(("Kandou", "ai;da")));
        assert_eq!(split_hint("Kandou;", ';'), Some(("Kandou", "")));
        assert_eq!(split_hint("Kandou+aida", '+'), Some(("Kandou", "aida")));
        assert_eq!(split_hint("Kandou", ';'), None);
    }

    #[test]
    fn only_an_uppercase_headed_okuri_nashi_body_with_kana_takes_a_hint() {
        assert!(is_hint_body("Kandou"));
        assert!(is_hint_body("Wa"));
        assert!(!is_hint_body("kandou"));
        assert!(!is_hint_body("OkonaU"));
        assert!(!is_hint_body("kanJi"));
        assert!(!is_hint_body("12"));
        assert!(!is_hint_body("K"));
        assert!(!is_hint_body(""));
    }

    #[test]
    fn the_romaji_of_a_conversion_takes_a_hint_after_it_only_with_a_hint_body() {
        assert!(takes_hint_after_conversion("Kandou", ';'));
        assert!(takes_hint_after_conversion("/Nihongo", ';'));
        assert!(takes_hint_after_conversion("Kandou;aida", ';'));
        assert!(!takes_hint_after_conversion("kandou", ';'));
        assert!(!takes_hint_after_conversion("OkonaU", ';'));
        assert!(!takes_hint_after_conversion(">teki", ';'));
        assert!(!takes_hint_after_conversion("12", ';'));
        assert!(!takes_hint_after_conversion("kandou;aida", ';'));
        assert!(!takes_hint_after_conversion("/", ';'));
    }

    #[test]
    fn the_hint_reading_ignores_case() {
        assert_eq!(hint_reading("Aida"), "あいだ");
        assert_eq!(hint_reading("aida"), "あいだ");
    }

    #[test]
    fn narrow_keeps_the_order_and_looks_at_every_character() {
        let chars = hint_chars(&[cand("平和"), cand("へいわ")]);
        assert!(chars.contains(&'平') && chars.contains(&'和') && chars.contains(&'へ'));
        let list = [cand("輪"), cand("和"), cand("話"), cand("平"), cand("わへ")];
        let got: Vec<String> = narrow(&list, &chars)
            .into_iter()
            .map(|c| c.display)
            .collect();
        assert_eq!(got, vec!["和", "平", "わへ"]);
        assert!(narrow(&list, &HashSet::new()).is_empty());
    }
}

// SPDX-FileCopyrightText: 2026 yuta <yusabo90002@gmail.com>
//
// SPDX-License-Identifier: GPL-3.0-or-later

//! Input context state management
//!
//! `SekkaContext` is the state machine that manages every state transition of the
//! input method, from accepting romaji input through generating, selecting and
//! committing conversion candidates.

use crate::candidate::{
    alphabet_hankaku_candidate, alphabet_zenkaku_candidate, build_candidates, hiragana_candidate,
    katakana_candidate, match_stage, sharp_number, sort_candidates, Candidate, CandidateKind,
};
use crate::conversion::{
    analyze_input, classify_input_shape, split_okuri, ConversionMode, InputShape,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::dictionary::{DictEntry, DictError, Dictionary, DictionaryMode, RomanKey};
use crate::fuzzy::{fuzzy_filter_roman, FuzzySearchConfig};
use crate::hint;
use crate::kana_romaji::kana_to_hepburn;
use crate::key_options::DEFAULT_SELECTION_KEYS;
use crate::romaji::{romaji_to_kana, stem_and_okuri_to_kana, symbols_only};
use crate::roman_index;
use crate::symspell;

/// The `score` value of a SymSpell tier-1 candidate (D-96, 03.1-01). Since
/// `sort_candidates` never compares scores across different tiers, a tier-1 score
/// only breaks ties within tier 1. The constant 1.0 is chosen because
/// `merge_candidate` folds scores by taking the maximum: any other value would lower
/// the score of exactly those candidates whose display string collides with tier 2
/// (JW<1.0) and break the ordering inside tier 1. No distance-based normalized value
/// is used (03.1-01 Open Questions 2 RESOLVED).
const SYMSPELL_TIER_SCORE: f64 = 1.0;

/// The prefix/suffix marker of SKK dictionaries (M005)
///
/// SKK-JISYO marks a prefix reading with a trailing `>` (`ちょう> /超/`) and a
/// suffix reading with a leading `>` (`>てき /的/`). Sekka buffers a typed `>` as
/// part of the romaji (see `dispatch_input` in capi.rs) and only interprets it at
/// Ctrl-J: a buffer containing it is looked up as one whole reading, exact match
/// only (`build_affix_candidates`).
pub(crate) const AFFIX_MARKER: char = '>';

/// Whether a dictionary key is a prefix/suffix reading (contains `AFFIX_MARKER`)
///
/// Such keys are reached only by exact lookup from an input that itself contains
/// the marker. Every fuzzy path of an ordinary conversion (SymSpell and the romaji
/// Jaro-Winkler search, for the master dictionary and the user dictionary alike)
/// skips them in `lookup_dictionary`, so their words never leak into ordinary
/// candidate lists and are never learned under a marked reading by accident. The
/// dictionary files and their indexes are left as they are (existing master
/// dictionaries and user dictionaries keep working unchanged).
fn is_affix_key(key: &str) -> bool {
    key.contains(AFFIX_MARKER)
}

/// Conversion state - the current state of the input context
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversionState {
    /// Input - key input is accumulating in the romaji buffer.
    Input,
    /// Converting - a transient state while conversion runs (never observed; it only occurs inside the immediate-commit path).
    Converting,
    /// Selecting - a second Ctrl-J right after a commit is reselecting among the
    /// candidates of the word just committed (D-06/D-08). The candidate window is
    /// shown only in this state.
    Selecting,
}

/// The entries `dict` has under `key`, without the words in `hidden` (#9)
///
/// A lookup error gives no entries, as the candidate building always treated it.
fn visible_entries(dict: &dyn Dictionary, key: &str, hidden: &[String]) -> Vec<DictEntry> {
    let mut entries = dict.lookup(key).unwrap_or_default();
    if !hidden.is_empty() {
        entries.retain(|e| !hidden.contains(&e.word));
    }
    entries
}

/// How a deletion names its candidate (#9): the word as shown and its
/// dictionary reading, an okuri-ari reading (「かんj」) written with `*` in
/// place of its okurigana letter (「かん*」)
fn purge_target_text(candidate: &Candidate) -> String {
    let reading = candidate
        .learn_pair
        .as_ref()
        .map_or(candidate.reading.as_str(), |(reading, _)| reading.as_str());
    let shown = match reading.strip_suffix(|c: char| c.is_ascii_alphabetic()) {
        Some(stem) if !stem.is_empty() => format!("{stem}*"),
        _ => reading.to_string(),
    };
    format!("{}（{shown}）", candidate.display)
}

/// Derives the dictionary key suffix of the okuri-ari key convention of SKK-JISYO.L
/// from the romaji of the okurigana
///
/// SKK-JISYO.L (and dictionaries derived from it) stores words with okurigana under
/// the key "stem reading + the first character of the okurigana romaji" (e.g.
/// かん+j=かんj, おこな+u=おこなu; verified against real data in
/// .planning/debug/g-01.1-6a-candidate-dedup.md and g-01.1-6b-kanji-ranking.md).
/// This function derives the single leading character to append to the dictionary
/// key. It returns `None` when the first character is non-ASCII or the okurigana is
/// empty (okuri-nashi), because appending a non-ASCII character would build a key
/// that does not exist in the dictionary.
fn okuri_key_suffix(okuri_romaji: &str) -> Option<char> {
    let first = okuri_romaji.chars().next()?;
    if first.is_ascii_alphabetic() {
        Some(first.to_ascii_lowercase())
    } else {
        None
    }
}

/// Merges dictionary-derived candidates by display string (deduplicating on display)
///
/// Keeps the first candidate that appears and folds the remaining fields into it
/// per the rules below (D-147, replacing the old "always take the maximum
/// value and score" rule; Phase 12, D-193: the folded value used to be the
/// selection count and is now the last-selected sequence number). The same spelling gets generated several times
/// both because the dictionary holds okuri-ari verbs under one key per
/// conjugating consonant (G-01.1-6a) and because the same word exists in the
/// master and user dictionaries, so it is folded at merge time.
///
/// Deduplication is confined to this scope (dictionary-derived candidates). The four
/// fallback candidates `build_candidate_list_for` appends - hiragana, katakana,
/// full-width alphabet and half-width alphabet - are excluded (spec.md:228-229
/// requires at least four, and the Ctrl-U/I/K/L/E direct switches of D-09 would no
/// longer be able to point at the first candidate of each kind).
///
/// Per-field merge rules:
/// - `last_selected`: the last-selected sequence number, folded by maximum only
///   among candidates from the same match stage (`match_stage`, D-147), so the
///   newer number wins when the same word is found in several dictionaries or
///   under several reading keys (D-193). A fuzzy-stage (tier 1/2) duplicate's
///   number is never carried into an exact-match (tier 0) duplicate,
///   because learning is recorded per reading (D-34/D-37): a word learned
///   under one reading's fuzzy hit must not push up a different reading's
///   exact match of the same word (RANK-01). When an exact match arrives
///   after a fuzzy duplicate (not reachable through the current push order,
///   see `lookup_dictionary`'s "Order:" paragraph, but not assumed here),
///   the exact match's own number replaces the fuzzy one's, and (for the same
///   reason) its `learn_pair` replaces the fuzzy one's too
/// - `tier`: folded by minimum (D-147, Pitfall 7), so this does not silently
///   depend on `lookup_dictionary` always pushing tier 0 before tier 1/2
/// - `score`: take the maximum
/// - `learn_pair`: **first wins within a stage** (whatever became `Some` first among
///   candidates of the same match stage is kept and is never overwritten by the
///   `learn_pair` of a later same-stage candidate). When an exact match arrives after
///   a fuzzy duplicate (the same defensive, currently-unreached branch described
///   above for `last_selected`), the exact match's own `learn_pair` takes over instead,
///   for the same reason as `last_selected` (D-147)
///
/// Why only `learn_pair` is first-wins (within a stage): `learn_pair` is the
/// **provenance** (D-32 / D-33) of "which reading and word pair to record into the
/// user dictionary when this candidate is committed", and the reading of the lookup
/// that first generated the candidate is the correct thing to record. Because the
/// dictionary holds okuri-ari verbs under one key per conjugating consonant
/// (G-01.1-6a), the same spelling can be generated from several reading keys, but the
/// one to record is the reading that hit first. Changing it to "last wins" or "merge",
/// as `last_selected` does, would surface as learning that does not take effect or that is
/// recorded against a different reading. This asymmetry is intentional. The one
/// exception is the cross-stage, exact-after-fuzzy case: learning is recorded per
/// reading (D-34/D-37), so a tier-0 candidate must be recorded under its own exact
/// reading rather than under an unrelated fuzzy reading that merely happened to arrive
/// first (D-147).
fn merge_candidate(
    all: &mut Vec<Candidate>,
    seen: &mut HashMap<String, usize>,
    candidate: Candidate,
) {
    if let Some(&index) = seen.get(&candidate.display) {
        let existing = &mut all[index];
        let existing_stage = match_stage(existing.tier);
        let candidate_stage = match_stage(candidate.tier);
        if candidate_stage == existing_stage {
            // Same stage: fold last_selected by maximum, exactly as before D-147.
            if candidate.last_selected > existing.last_selected {
                existing.last_selected = candidate.last_selected;
            }
        } else if candidate_stage < existing_stage {
            // An exact match arrived after a fuzzy duplicate. Not reachable
            // through the current push order (tier 0 -> 1 -> 2), but only the
            // exact match's own last_selected must survive here (D-147, Pitfall 2).
            existing.last_selected = candidate.last_selected;
            // For the same reason: learning is recorded per reading (D-34/D-37),
            // so a tier-0 candidate must be recorded under its own exact reading,
            // not the unrelated fuzzy reading that happened to arrive first.
            if candidate.learn_pair.is_some() {
                existing.learn_pair = candidate.learn_pair;
            }
        }
        // candidate_stage > existing_stage: a fuzzy-stage duplicate arrived after
        // an exact match. Its last_selected must never be carried into the exact
        // match (D-147, RANK-01) - leave `existing.last_selected` untouched.
        if candidate.score > existing.score {
            existing.score = candidate.score;
        }
        if candidate.tier < existing.tier {
            existing.tier = candidate.tier;
        }
    } else {
        seen.insert(candidate.display.clone(), all.len());
        all.push(candidate);
    }
}

/// Extracts the runs of consecutive digits in order of appearance and returns the
/// string with each run replaced by a single `#` (ported from upstream
/// `emacs/sekka-henkan.el:150-155`, branch 4 of D-21)
///
/// `"2023nen"` -> `("#nen".to_string(), vec!["2023".to_string()])`.
/// `"12;34"` -> `("#;#".to_string(), vec!["12".to_string(), "34".to_string()])`.
fn replace_digit_runs_with_hash(raw: &str) -> (String, Vec<String>) {
    let mut result = String::new();
    let mut runs: Vec<String> = Vec::new();
    let mut chars = raw.chars().peekable();

    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            let mut run = String::new();
            run.push(c);
            while let Some(&next) = chars.peek() {
                if next.is_ascii_digit() {
                    run.push(next);
                    chars.next();
                } else {
                    break;
                }
            }
            runs.push(run);
            result.push('#');
        } else {
            result.push(c);
        }
    }

    (result, runs)
}

/// Collects every marker consisting of a `#` and the single digit right after it, in
/// order of appearance, and substitutes them positionally from `num_runs` (ported from
/// upstream `emacs/sekka-henkan.el:169-182`, branch 4 of D-21)
///
/// Returns `None` - dropping the candidate entirely - when the number of markers does
/// not equal `num_runs.len()` (upstream's skip rule). On a match, the i-th marker from
/// the left is replaced exactly once by the result of
/// `sharp_number(marker string, &num_runs[i])`.
/// **The pairing is by position of appearance, not by the marker's number** - the N in
/// `#N` is the conversion type the dictionary specifies (`#1` full-width / `#2` per-digit
/// kanji numerals / `#3` positional kanji numerals / `#8` commas every three digits /
/// anything else no conversion), not
/// "which digit run this is". To avoid the accident of inserting the wrong number in a
/// word where the same `#3` appears twice, the result is built by walking the original
/// character positions exactly once rather than by a value-based replacement like
/// `String::replacen`.
fn substitute_sharp_markers(word: &str, num_runs: &[String]) -> Option<String> {
    let chars: Vec<char> = word.chars().collect();

    // First pass: count the markers (used for the early count-mismatch check).
    let mut marker_count = 0;
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '#' && chars.get(i + 1).is_some_and(|c| c.is_ascii_digit()) {
            marker_count += 1;
            i += 2;
        } else {
            i += 1;
        }
    }

    if marker_count != num_runs.len() {
        return None;
    }

    // Second pass: substitute while building in order of appearance.
    let mut result = String::new();
    let mut marker_index = 0;
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '#' && chars.get(i + 1).is_some_and(|c| c.is_ascii_digit()) {
            let marker = format!("#{}", chars[i + 1]);
            let converted = sharp_number(&marker, &num_runs[marker_index]);
            result.push_str(&converted);
            marker_index += 1;
            i += 2;
        } else {
            result.push(chars[i]);
            i += 1;
        }
    }

    Some(result)
}

/// Whether a dictionary candidate still shows a number marker (`#0`, `#1`, ...) that has
/// no digits to stand for
///
/// Only a word filed under a reading containing `#` holds number markers. A word under an
/// ordinary reading that happens to spell `#1` (one the user registered, say) is plain
/// text.
fn has_unfilled_marker(candidate: &Candidate) -> bool {
    candidate.reading.contains('#') && substitute_sharp_markers(&candidate.display, &[]).is_none()
}

/// The unsent committed candidate placed in the preedit in the commit display state
/// (revised D-08)
///
/// Updated on every staging by Ctrl-J (`convert_and_stage`) and on every confirmation
/// during reselection (`confirm`). It has not been sent to the application yet and
/// only reaches `committed_output` once `flush_last_commit` is called (D-10/D-12).
#[derive(Clone)]
struct LastCommit {
    /// The string placed in the preedit in the commit display state.
    text: String,
    /// The candidate list as of staging (restored on reselection).
    candidates: Vec<Candidate>,
    /// The index that was selected at staging time.
    index: usize,
    /// The romaji this word was converted from, before conversion (D-160, Phase
    /// 9). BackSpace in the commit display state, and during reselection
    /// (D-161), reverts to this instead of committing, deleting its last
    /// character (see `SekkaContext::backspace`). `confirm` carries this value
    /// over from the `last_commit` that was active before reselection began, so
    /// a word confirmed during reselection reverts to the same original romaji
    /// as the word it replaced.
    raw_romaji: String,
    /// The kana of the romaji the user typed, before conversion (D-168, Phase
    /// 10). Not `Candidate.reading` (the dictionary headword) - the reading a
    /// user-word registration records is what the user actually typed, even
    /// when the staged candidate came from a dictionary entry filed under a
    /// different headword (SymSpell fuzzy match). Non-empty only for
    /// `CaseBased` / `HiraganaConvertible` input (okuri-ari input carries its
    /// okuri-ari key too, #5); empty for `NumberOnly`, `NumberPrefixed` and
    /// `Symbol` input (D-169 refuses registration on those). `confirm`
    /// carries this value over exactly like `raw_romaji`.
    reading: TypedReading,
    /// The body's candidates before a hint narrowed them (M012), or `None` when
    /// no hint narrowed `candidates`. A switch to a kind the narrowed list does
    /// not have (Ctrl-U, Ctrl-I/Ctrl-K, Ctrl-L, ...) picks it from this list
    /// instead, which then replaces `candidates`. `confirm` carries it over.
    unnarrowed: Option<Vec<Candidate>>,
}

/// The reading a user-word registration records, as the user typed it (D-168)
///
/// Built for `CaseBased` / `HiraganaConvertible` input only; every other
/// shape leaves it empty (`Default`), and `begin_registration` refuses an
/// empty one (D-169). Okuri-ari input (`KaKu`, `kanJi`) carries `okuri`: the
/// word is then recorded under the okuri-ari key of SKK-JISYO.L (stem kana
/// plus the first letter of the okurigana romaji, as learning records it),
/// stem only, so that one registration serves every conjugation.
#[derive(Clone, Default)]
struct TypedReading {
    /// The kana of everything typed (stem and okurigana): what a reset
    /// during registration commits (D-180).
    kana: String,
    /// What the registration shows: `kana`, or for okuri-ari input the stem
    /// kana, `*` and the okurigana kana (「か*く」, the form libskk shows).
    shown: String,
    /// The okuri-ari key and okurigana, `None` for okuri-nashi input.
    okuri: Option<OkuriReading>,
}

/// The okuri-ari part of a `TypedReading`
#[derive(Clone)]
struct OkuriReading {
    /// The dictionary key the word is recorded under (「かk」).
    key: String,
    /// The okurigana kana as typed (「く」, 「べる」, 「った」).
    kana: String,
}

impl TypedReading {
    /// The reading of okuri-nashi input: shown and recorded as typed
    fn plain(kana: String) -> Self {
        TypedReading {
            shown: kana.clone(),
            kana,
            okuri: None,
        }
    }

    /// The reading of okuri-ari input, or the empty reading when the
    /// okurigana romaji has no okuri-ari key letter (`okuri_key_suffix`)
    fn with_okuri(stem_kana: &str, okuri_kana: &str, okuri_romaji: &str) -> Self {
        let Some(suffix) = okuri_key_suffix(okuri_romaji) else {
            return TypedReading::default();
        };
        TypedReading {
            kana: format!("{}{}", stem_kana, okuri_kana),
            shown: format!("{}*{}", stem_kana, okuri_kana),
            okuri: Some(OkuriReading {
                key: format!("{}{}", stem_kana, suffix),
                kana: okuri_kana.to_string(),
            }),
        }
    }

    /// Whether a word can be registered under this reading (D-169): it is
    /// not empty, and none of its kana is romaji the converter could not turn
    /// into kana (`Kanj` -> 「かんj」, which would collide with an okuri-ari
    /// key). For okuri-ari input both the stem and the okurigana count, and
    /// the stem must not be empty.
    fn is_registrable(&self) -> bool {
        if self.kana.is_empty() || self.kana.chars().any(|c| c.is_ascii()) {
            return false;
        }
        match &self.okuri {
            Some(okuri) => self.kana.len() > okuri.kana.len(),
            None => true,
        }
    }

    /// The dictionary key, the word to record and the text to commit for a
    /// finished registration of `draft`, or `None` when nothing is left to
    /// record. Okuri-nashi: `draft` as-is under `kana`. Okuri-ari: the longest
    /// leading part of the okurigana that `draft` ends with is removed (so
    /// 「調べる」 and 「調べ」 both record 「調」 for `ShiraBeru`), the stem is
    /// recorded under the okuri-ari key, and the stem plus the typed
    /// okurigana is committed.
    fn registration_of(&self, draft: &str) -> Option<(String, String, String)> {
        match &self.okuri {
            None => (!draft.is_empty())
                .then(|| (self.kana.clone(), draft.to_string(), draft.to_string())),
            Some(okuri) => {
                let stem = strip_okurigana(draft, &okuri.kana);
                (!stem.is_empty()).then(|| {
                    (
                        okuri.key.clone(),
                        stem.to_string(),
                        format!("{}{}", stem, okuri.kana),
                    )
                })
            }
        }
    }
}

/// Removes from the end of `word` the longest leading part of `okurigana`
/// that `word` ends with (「調べる」/「べる」 -> 「調」, 「調べ」/「べる」 -> 「調」,
/// 「解り」/「る」 -> 「解り」). A word that ends with none of it is returned
/// unchanged, so a stem that merely ends in kana of the same row
/// (「途切れ」 for `TogireRu`) is kept.
fn strip_okurigana<'a>(word: &'a str, okurigana: &str) -> &'a str {
    let ends: Vec<usize> = okurigana
        .char_indices()
        .map(|(i, c)| i + c.len_utf8())
        .collect();
    for &end in ends.iter().rev() {
        if let Some(stem) = word.strip_suffix(&okurigana[..end]) {
            return stem;
        }
    }
    word
}

/// What a hint key typed after Ctrl-J returns to (M021)
///
/// A hint key pressed on the staged first candidate or in the reselection puts
/// the romaji of that Ctrl-J back into the buffer with the key appended, and
/// keeps the staged candidate here so that Esc and Ctrl-G can put it back.
#[derive(Clone)]
struct HintReturn {
    /// The staged candidate shown before the hint key, exactly as it was (a
    /// kind switch by Ctrl-U/Ctrl-I/Ctrl-K included; the reselection's own
    /// selection is not, as with `cancel`).
    staged: LastCommit,
    /// The byte length of the romaji before the hint key. Once BackSpace
    /// shortens the buffer to this length the hint key is gone, and so is the
    /// way back.
    typed_len: usize,
}

/// A candidate list built for one conversion (`SekkaContext::build_conversion`)
struct BuiltConversion {
    /// The candidates, narrowed by the hint when one applied
    candidates: Vec<Candidate>,
    /// The typed reading for registration and learning (D-168)
    reading: TypedReading,
    /// The candidates before narrowing, when a hint narrowed them (M012)
    unnarrowed: Option<Vec<Candidate>>,
}

/// Japanese input context
///
/// The state machine that centrally manages accepting romaji input, kana conversion,
/// dictionary lookup, candidate selection and committed output. Used from input
/// frameworks such as fcitx5.
pub struct SekkaContext {
    /// The unconverted romaji input buffer.
    romaji_buffer: String,
    /// The string to display as the preedit.
    preedit: String,
    /// The current conversion state.
    state: ConversionState,
    /// The current conversion candidate list.
    candidates: Vec<Candidate>,
    /// The index of the selected candidate (-1 = nothing selected).
    candidate_index: i32,
    /// The dictionary list to consult.
    dictionaries: Vec<Arc<dyn Dictionary>>,
    /// Committed output text (taken with poll_output).
    committed_output: Option<String>,
    /// Cache of what was just committed (for reselection; invalidated by any other key input or by a reset, per D-06).
    last_commit: Option<LastCommit>,
    /// The active word-registration session, if any (D-170/D-171/D-172,
    /// Phase 10). Some the whole time a user is in the registration mode
    /// entered by Ctrl-R; while Some, this context's own `last_commit`,
    /// `state`, `candidates`, `candidate_index` and `preedit` are frozen at
    /// the moment Ctrl-R was pressed and restored as-is by cancellation (a
    /// later plan). `Box` keeps `SekkaContext` from being infinitely sized by
    /// its own recursive field (`RegistrationSession.inner` is itself a
    /// `SekkaContext`, D-171).
    registration: Option<Box<RegistrationSession>>,
    /// The moment the real-time guide window ends, set by every trigger key
    /// (D-230). Only the top-level context ever sets it - the inner contexts of
    /// word registration are created by `SekkaContext::new()` and keep `None`.
    guide_deadline: Option<Instant>,
    /// When the last key reached this context (`note_key_at`), for the always-on
    /// guide: a consonant waiting for its vowel keeps the last guide until
    /// `GUIDE_SETTLE` after it. Only the top-level context ever sets it.
    last_key_at: Option<Instant>,
    /// The hint key in effect (M012), or `None` when hints are off. Read when the
    /// candidates are built (Ctrl-J, the guide), so a change made while typing
    /// applies from the next Ctrl-J.
    hint_key: Option<char>,
    /// The sticky shift key, or `None` when sticky shift is off. Only the symbol
    /// rules read it (`buffers_symbol`).
    sticky_key: Option<char>,
    /// The keys that pick a candidate on the shown page of the candidate window
    /// (M013), in label order. Their number is the page size. Never empty.
    selection_keys: Vec<char>,
    /// The staged candidate a hint typed after Ctrl-J returns to (M021), `Some`
    /// only while that hint is being typed (the romaji buffer then holds the
    /// romaji of that Ctrl-J, the hint key and what follows it).
    hint_return: Option<HintReturn>,
    /// Deleting a dictionary entry with Ctrl-X (#9), `None` when nothing about
    /// it is going on or shown.
    purge: Option<Purge>,
}

/// Deleting a dictionary entry with Ctrl-X (#9)
///
/// Ctrl-X on the staged first candidate goes straight to `Confirming` it; in
/// the candidate window it starts `Picking`, and a selection key then names
/// the candidate to confirm. Enter deletes it (`confirm_purge`), Esc or Ctrl-G
/// keeps it (`cancel_purge`). What happened is left as a `Notice` until the
/// next key.
#[derive(Clone, Debug, PartialEq)]
enum Purge {
    /// In the candidate window, waiting for the selection key of the
    /// candidate to delete.
    Picking,
    /// Waiting for Enter (delete) or Esc / Ctrl-G (keep). `index` is the
    /// candidate's position in the list on screen: the candidate window's
    /// list while Selecting, the staged list otherwise.
    Confirming {
        /// The position of the candidate to delete.
        index: usize,
    },
    /// One line about the last Ctrl-X, shown until the next key.
    Notice(String),
}

/// The label that starts every line about deleting an entry (#9), followed by
/// a half-width space as `REGISTRATION_LABEL` is.
const PURGE_LABEL: &str = "削除 ";

/// The label shown in the popup while registering a word (D-170). The
/// trailing character is a half-width space, matching the plan's
/// `registration_prompt()` layout (each reading segment already ends in a
/// half-width space, so the label reads naturally right after it).
const REGISTRATION_LABEL: &str = "登録 ";

/// How long the real-time guide stays on after the last trigger key (GUIDE-02 /
/// D-229). Upstream kiyoka/sekka uses the same 30 seconds.
pub const GUIDE_WINDOW: Duration = Duration::from_secs(30);

/// How long the always-on guide keeps the last guide while a consonant waits
/// for its vowel, before it shows what Ctrl-J gives for the input as it is.
/// Typing goes on faster than this (the average gap between two keys is about
/// 240 ms, Dhakal et al., CHI 2018), so while typing on the guide does not
/// change at each consonant, and once the typing stops it shows the real result.
pub const GUIDE_SETTLE: Duration = Duration::from_millis(400);

/// One step of word registration (D-170/D-171/D-172, ARCHITECTURE case C)
///
/// A `RegistrationSession` is created by `begin_registration` and consumed by
/// `finish_registration`. `inner` is a plain `SekkaContext` used exactly like
/// an ordinary input context - romaji input and Ctrl-J conversion work inside
/// it unmodified - and because `inner.registration` can itself become `Some`,
/// this struct alone represents D-171's unbounded recursion (entering
/// registration again from inside a registration session nests another
/// `RegistrationSession` inside `inner`).
struct RegistrationSession {
    /// The reading being registered (D-168): a copy of `last_commit.reading`
    /// at the moment Ctrl-R was pressed. Never changes for the lifetime of
    /// this step.
    reading: TypedReading,
    /// This step's own input context. Everything the user types while this
    /// step is the innermost one goes through `inner` exactly like ordinary
    /// input; its commits never reach `committed_output` directly (they are
    /// absorbed into `draft` by `absorb_registration_output`, REG-02).
    inner: SekkaContext,
    /// The word being assembled, standing in for "the application" while
    /// registering (D-175). Whatever `inner` commits is inserted at `cursor`.
    draft: String,
    /// This step's own cursor inside `draft`, counted in Unicode code points
    /// (`char`s), always in `0..=draft.chars().count()`. Starts at 0 when the
    /// step begins; every insertion moves it past the inserted text. Each
    /// nested step keeps its own cursor.
    cursor: usize,
}

impl RegistrationSession {
    /// Byte offset of `cursor` inside `draft`
    fn cursor_byte(&self) -> usize {
        self.draft
            .char_indices()
            .nth(self.cursor)
            .map_or(self.draft.len(), |(index, _)| index)
    }

    /// Inserts `text` at the cursor and moves the cursor past it
    fn insert_at_cursor(&mut self, text: &str) {
        let at = self.cursor_byte();
        self.draft.insert_str(at, text);
        self.cursor += text.chars().count();
    }

    /// Whether this step's `inner` shows nothing of its own: no romaji being
    /// typed, no staged candidate and no candidate window. Cursor movement
    /// and forward deletion act on `draft` only in this case; they never
    /// confirm or change what `inner` is showing themselves - capi's
    /// `handle_registration_key` commits it first, through the same path the
    /// key takes outside registration, so it is idle by the time they run.
    fn inner_is_idle(&self) -> bool {
        let inner = &self.inner;
        inner.state == ConversionState::Input
            && inner.romaji_buffer.is_empty()
            && inner.preedit.is_empty()
            && inner.last_commit.is_none()
            && inner.candidates.is_empty()
    }
}

/// A cursor movement inside the word being assembled during word
/// registration (`SekkaContext::move_registration_cursor`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationCursorMove {
    /// One character towards the start of the word (Left)
    Left,
    /// One character towards the end of the word (Right)
    Right,
    /// To the start of the word (Home)
    Home,
    /// To the end of the word (End)
    End,
}

/// A dictionary seen through a context forked for a query
/// (`SekkaContext::fork_without_learning`)
///
/// Every read passes through to the shared dictionary; `record_selection` and
/// `save` do nothing, so running keys on the fork never learns and never
/// writes the user dictionary.
struct NoLearningDictionary {
    inner: Arc<dyn Dictionary>,
}

impl Dictionary for NoLearningDictionary {
    fn lookup(&self, reading: &str) -> Result<Vec<crate::dictionary::DictEntry>, DictError> {
        self.inner.lookup(reading)
    }

    fn prefix_search(
        &self,
        prefix: &str,
    ) -> Result<Vec<(String, Vec<crate::dictionary::DictEntry>)>, DictError> {
        self.inner.prefix_search(prefix)
    }

    fn path(&self) -> &std::path::Path {
        self.inner.path()
    }

    fn mode(&self) -> DictionaryMode {
        self.inner.mode()
    }

    fn record_selection(&self, _reading: &str, _word: &str) -> Result<(), DictError> {
        Ok(())
    }

    fn purge(&self, _reading: &str, _word: &str, _hide: bool) -> Result<(), DictError> {
        Ok(())
    }

    fn hidden_words(&self, reading: &str) -> Result<Vec<String>, DictError> {
        self.inner.hidden_words(reading)
    }

    fn save(&self) -> Result<(), DictError> {
        Ok(())
    }

    fn roman_bucket(&self, roman_prefix: &str) -> Result<Vec<RomanKey>, DictError> {
        self.inner.roman_bucket(roman_prefix)
    }

    fn symspell_bucket(&self, variant: &str) -> Result<Vec<String>, DictError> {
        self.inner.symspell_bucket(variant)
    }
}

impl Default for SekkaContext {
    fn default() -> Self {
        Self::new()
    }
}

impl SekkaContext {
    /// Creates a new input context
    pub fn new() -> Self {
        SekkaContext {
            romaji_buffer: String::new(),
            preedit: String::new(),
            state: ConversionState::Input,
            candidates: Vec::new(),
            candidate_index: -1,
            dictionaries: Vec::new(),
            committed_output: None,
            last_commit: None,
            registration: None,
            guide_deadline: None,
            last_key_at: None,
            hint_key: None,
            sticky_key: None,
            selection_keys: DEFAULT_SELECTION_KEYS.chars().collect(),
            hint_return: None,
            purge: None,
        }
    }

    /// Sets the keys that pick a candidate in the candidate window (M013)
    ///
    /// `keys` lists the labels in order and their number is the page size. The
    /// caller validates it (`key_options::is_valid_selection_keys` or
    /// `key_options::is_valid_selection_keys_with_symbols`); an empty
    /// `keys` is ignored so the page size never becomes zero. Also applies to
    /// every word-registration step in progress. Nothing else changes: the
    /// romaji, the candidates and the selected index stay as they are.
    pub fn set_selection_keys(&mut self, keys: &str) {
        if keys.is_empty() {
            return;
        }
        self.selection_keys = keys.chars().collect();
        if let Some(session) = self.registration.as_mut() {
            session.inner.set_selection_keys(keys);
        }
    }

    /// The keys that pick a candidate in the candidate window, in label order (M013)
    pub fn selection_keys(&self) -> &[char] {
        &self.selection_keys
    }

    /// The number of candidates on one page of the candidate window (M013)
    pub fn page_size(&self) -> usize {
        self.selection_keys.len()
    }

    /// Sets the hint key (M012), or turns hints off with `None`
    ///
    /// Also applies to every word-registration step in progress. Nothing else
    /// changes: what is typed so far is judged with the new key at the next
    /// Ctrl-J.
    pub fn set_hint_key(&mut self, key: Option<char>) {
        self.hint_key = key;
        if let Some(session) = self.registration.as_mut() {
            session.inner.set_hint_key(key);
        }
    }

    /// The hint key in effect (M012)
    pub fn hint_key(&self) -> Option<char> {
        self.hint_key
    }

    /// Sets the sticky shift key (`None` when sticky shift is off), which the
    /// symbol rules leave alone (`buffers_symbol`)
    ///
    /// Also applies to every word-registration step in progress.
    pub fn set_sticky_key(&mut self, key: Option<char>) {
        self.sticky_key = key;
        if let Some(session) = self.registration.as_mut() {
            session.inner.set_sticky_key(key);
        }
    }

    /// Whether a press of `ch` is buffered as the hint key (M012)
    ///
    /// True only when `ch` is the hint key, the input state has no staged
    /// candidate, and the romaji so far (a held `/` aside) is a body that can
    /// take a hint (`hint::is_hint_body`) or already holds the hint key. The
    /// frontend asks this only for keys that are not romaji characters (`+` and
    /// the like); anywhere else such a key keeps its existing handling.
    pub fn accepts_hint_key(&self, ch: char) -> bool {
        if self.hint_key != Some(ch)
            || self.state != ConversionState::Input
            || self.last_commit.is_some()
        {
            return false;
        }
        let typed = self
            .romaji_buffer
            .strip_prefix('/')
            .unwrap_or(&self.romaji_buffer);
        typed.contains(ch) || hint::is_hint_body(typed)
    }

    /// Starts a hint after Ctrl-J when `ch` is the hint key (M021)
    ///
    /// On the staged first candidate or in the reselection, when `ch` is the
    /// hint key and the romaji of that Ctrl-J can take a hint
    /// (`hint::takes_hint_after_conversion`), the staged candidate is neither
    /// committed nor learned: the candidate window closes, the romaji of that
    /// Ctrl-J (a held `/` included) goes back into the buffer with `ch`
    /// appended, and the staged candidate is kept for `cancel_hint`. From there
    /// on it is ordinary romaji input, so the next Ctrl-J narrows as a hint
    /// typed before converting does.
    ///
    /// # Returns
    /// true when the hint was started; false (nothing changes) otherwise, and
    /// the key keeps its existing handling
    pub fn begin_hint_after_conversion(&mut self, ch: char) -> bool {
        if self.hint_key != Some(ch) || self.registration.is_some() {
            return false;
        }
        let takes_hint = self
            .last_commit
            .as_ref()
            .is_some_and(|last| hint::takes_hint_after_conversion(&last.raw_romaji, ch));
        if !takes_hint {
            return false;
        }
        let Some(staged) = self.last_commit.take() else {
            return false;
        };
        self.state = ConversionState::Input;
        self.candidates.clear();
        self.candidate_index = -1;
        self.romaji_buffer = staged.raw_romaji.clone();
        self.romaji_buffer.push(ch);
        self.preedit = self.romaji_buffer.clone();
        self.hint_return = Some(HintReturn {
            typed_len: staged.raw_romaji.len(),
            staged,
        });
        true
    }

    /// Whether a hint started after Ctrl-J is being typed (M021)
    pub fn is_typing_hint_after_conversion(&self) -> bool {
        self.hint_return.is_some()
    }

    /// Puts back the staged candidate shown before a hint typed after Ctrl-J
    /// (Esc and Ctrl-G, M021)
    ///
    /// The romaji typed since is dropped, nothing is committed and nothing is
    /// learned. What comes back is the staged first candidate itself, so the
    /// next Esc acts as it does there.
    ///
    /// # Returns
    /// true when a hint was being typed and the candidate was put back; false
    /// (nothing changes) otherwise
    pub fn cancel_hint(&mut self) -> bool {
        if self.state != ConversionState::Input {
            return false;
        }
        let Some(back) = self.hint_return.take() else {
            return false;
        };
        self.romaji_buffer.clear();
        self.preedit = back.staged.text.clone();
        self.last_commit = Some(back.staged);
        true
    }

    /// Processes key input
    ///
    /// When `is_ctrl_j` is true:
    /// - in the Selecting state, move to the head of the next page (M013,
    ///   `next_page`)
    /// - in the Input state with a non-empty romaji buffer, convert and place the first
    ///   candidate in the preedit (revised D-08; nothing is sent to the application yet)
    /// - in the Input state with an empty romaji buffer, enter reselection mode when
    ///   there is a staged candidate (D-06)
    /// - otherwise, do not consume the key
    ///
    /// When `is_ctrl_j` is false, the character is appended to the romaji buffer, only
    /// in the Input state. Any unsent staged candidate is committed here (D-12).
    ///
    /// # Returns
    /// true when the input was consumed, false when nothing was done.
    pub fn process_key(&mut self, ch: char, is_ctrl_j: bool) -> bool {
        if is_ctrl_j {
            return match self.state {
                ConversionState::Selecting => {
                    self.next_page();
                    true
                }
                ConversionState::Input if !self.romaji_buffer.is_empty() => {
                    self.convert_and_stage()
                }
                ConversionState::Input if self.last_commit.is_some() => self.begin_reselect(),
                _ => false,
            };
        }

        // Character input is accepted only in the Input state.
        if self.state != ConversionState::Input {
            return false;
        }

        // Any unsent staged candidate is committed here (D-12).
        // This must happen before pushing into the romaji buffer - in the other order,
        // the preedit.clear() of the flush would wipe out the new romaji.
        self.flush_last_commit();
        // Append to the romaji buffer.
        self.romaji_buffer.push(ch);
        // Update the preedit with the contents of the romaji buffer.
        self.preedit = self.romaji_buffer.clone();
        true
    }

    /// Commits the contents of the romaji buffer as they are, preserving case (D-03)
    ///
    /// In the Input state with a non-empty romaji buffer, emits the contents as committed
    /// output and clears the buffer and the preedit. Does nothing when the buffer is
    /// empty. In either case, any unsent staged candidate is committed here (D-12).
    ///
    /// # Returns
    /// true when something was committed, or when only a flush happened,
    /// false when the buffer was empty, there was no staged candidate and nothing happened
    pub fn commit_raw_romaji(&mut self) -> bool {
        // RESEARCH.md Pitfall 1: when a non-character key arrives in the commit display
        // state with an empty buffer, returning false even though the flush produced
        // output would make capi.rs return consumed=0, and the commit would be
        // overwritten by the next event and silently disappear. Early returns must always
        // use this return value.
        let flushed = self.flush_last_commit();
        if self.state != ConversionState::Input || self.romaji_buffer.is_empty() {
            return flushed;
        }
        let text = std::mem::take(&mut self.romaji_buffer);
        self.committed_output = Some(text);
        self.preedit.clear();
        self.hint_return = None;
        true
    }

    /// Commits the romaji buffer as it is and holds a `/` at the head of the buffer
    /// (D-219/D-220, Phase 15)
    ///
    /// The slash separator: what was typed before the `/` is not converted but
    /// committed as it is, and the `/` waits at the head of the romaji buffer (no
    /// separate flag). Ctrl-J later drops exactly that one `/` and converts only what
    /// follows it (`convert_and_stage`, D-221). A buffer that is already just a held
    /// `/` is committed as the character and a new `/` is held (a chain of slashes).
    ///
    /// # Returns
    /// true when the buffer was not empty in the Input state (it was committed and a
    /// `/` is now held); false when nothing happened (the buffer was empty or the
    /// state is not Input), in which case the caller falls through to D-158.
    pub fn commit_and_hold_slash(&mut self) -> bool {
        if self.state != ConversionState::Input || self.romaji_buffer.is_empty() {
            return false;
        }
        debug_assert!(
            self.last_commit.is_none() || self.romaji_buffer.is_empty(),
            "the romaji buffer is empty in the commit display state (revised D-08)"
        );
        self.commit_raw_romaji();
        self.romaji_buffer.push('/');
        self.preedit = self.romaji_buffer.clone();
        true
    }

    /// Whether the symbol `ch` is buffered like a romaji character
    ///
    /// False only when `ch` is the hint key in effect or the sticky shift key,
    /// which keep their own handling. The frontend asks this only for the symbols
    /// that are not romaji characters (`(` `)` `{` `}` `*`).
    pub fn buffers_symbol(&self, ch: char) -> bool {
        self.hint_key != Some(ch) && self.sticky_key != Some(ch)
    }

    /// Commits whatever this key event commits and appends `ch` to it (D-158)
    ///
    /// Calls `commit_raw_romaji()` first (its own D-12 flush and romaji-buffer
    /// commit) but ignores its return value: whether to append is decided by
    /// whether `committed_output` ends up `Some`, not by `commit_raw_romaji`'s
    /// return value. This matters because the caller (`dispatch_input` in
    /// capi.rs) already ran the single D-12 flush point for this key event before
    /// calling here; when that flush produced the commit-display word,
    /// `committed_output` already holds it and `commit_raw_romaji`'s own internal
    /// flush finds nothing left to flush and its romaji buffer is empty, so it
    /// returns `false` even though there is something to append to (09-RESEARCH
    /// Pattern 1's sketch corrected this way, Pitfall 2). This relies on
    /// `committed_output` being empty at the start of a key event (the C++ side
    /// polls it via `checkAndCommit()` on every consumed key).
    ///
    /// # Returns
    /// true when something was committed (`ch` was appended to it),
    /// false when there was nothing to commit (the buffer was empty, there was no
    /// staged candidate and the D-12 flush produced nothing)
    pub fn commit_with_trailing_char(&mut self, ch: char) -> bool {
        self.commit_raw_romaji();
        match &mut self.committed_output {
            Some(text) => {
                text.push(ch);
                true
            }
            None => false,
        }
    }

    /// Commits whatever this key event commits and appends `ch`, even when there is
    /// nothing else to commit (D-185, Phase 11)
    ///
    /// The Alt-stripped character of a printable key held with Alt alone is always
    /// committed: appended to whatever this key event commits (the romaji buffer, or
    /// the commit-display word the caller's D-12 flush already produced, like
    /// `commit_with_trailing_char`), or committed alone when there is nothing else.
    /// Unlike D-158, it is consumed even then, because leaving it unconsumed would
    /// hand the application the Alt-modified key. D-12 learning is unchanged: the
    /// flush goes through `flush_last_commit` as before.
    pub fn commit_alt_passthrough_char(&mut self, ch: char) {
        self.commit_raw_romaji();
        match &mut self.committed_output {
            Some(text) => text.push(ch),
            None => self.committed_output = Some(ch.to_string()),
        }
    }

    /// Reverts to the original romaji on BackSpace, or edits the romaji buffer
    /// (D-160/D-161, Phase 9)
    ///
    /// D-13 used to say: in the commit display state with an empty buffer,
    /// BackSpace committed the staged word and the caller (capi.rs) then
    /// forwarded BackSpace to the application as it is. D-160 replaces this: the
    /// commit display state reverts to the `raw_romaji` of `last_commit` instead
    /// of committing it, deleting `raw_romaji`'s last character. D-161 does the
    /// same during reselection, after first closing the candidate window (the
    /// same three resets as `cancel`). Nothing is committed and nothing is
    /// learned in either case (D-12's `flush_last_commit` is never called here).
    /// When there is no staged candidate, the ordinary "delete the last character
    /// of the romaji buffer" behaviour (Pitfall 3) is unchanged.
    ///
    /// # Returns
    /// true when the candidate window was closed and/or a staged candidate was
    /// reverted to romaji, or when the buffer was edited; false when the buffer
    /// was empty, there was no staged candidate and nothing happened
    pub fn backspace(&mut self) -> bool {
        // D-161: closes the candidate window first when reselecting. `last_commit`
        // is still Some afterward (`begin_reselect` clones it but never takes it),
        // so the revert below still applies.
        if self.state == ConversionState::Selecting {
            self.state = ConversionState::Input;
            self.candidates.clear();
            self.candidate_index = -1;
        }

        // D-160: an unsent staged candidate reverts to its original romaji instead
        // of being committed. `last_commit` is taken first so the invariant
        // "last_commit Some => romaji_buffer empty" holds throughout (the buffer
        // is written only after last_commit has become None).
        if let Some(last) = self.last_commit.take() {
            self.romaji_buffer = last.raw_romaji;
            self.romaji_buffer.pop();
            self.preedit = self.romaji_buffer.clone();
            return true;
        }

        if self.state != ConversionState::Input || self.romaji_buffer.is_empty() {
            return false;
        }
        self.romaji_buffer.pop();
        self.preedit = self.romaji_buffer.clone();
        // M021: deleting the hint key of a hint typed after Ctrl-J drops the way
        // back to the staged candidate; from here on it is plain romaji.
        if self
            .hint_return
            .as_ref()
            .is_some_and(|back| self.romaji_buffer.len() <= back.typed_len)
        {
            self.hint_return = None;
        }
        true
    }

    /// Returns a reference to the preedit string
    pub fn get_preedit(&self) -> &str {
        &self.preedit
    }

    /// Returns a reference to the current conversion candidate list
    pub fn get_candidates(&self) -> &[Candidate] {
        &self.candidates
    }

    /// Returns the index of the selected candidate (-1 = nothing selected)
    pub fn get_candidate_index(&self) -> i32 {
        self.candidate_index
    }

    /// Takes the committed output text
    ///
    /// Returns Some(String) and clears the internal buffer when there is output, and
    /// None otherwise.
    pub fn poll_output(&mut self) -> Option<String> {
        self.committed_output.take()
    }

    /// The single exit through which an unsent staged candidate first reaches the
    /// application (D-10/D-12)
    ///
    /// When `last_commit` is Some, emits its string into `committed_output`, clears the
    /// preedit and returns `true`. The caller uses this return value to decide whether to
    /// forward the key. When `last_commit` is None, it does nothing and returns `false`.
    ///
    /// Learning is recorded only when the `learn_pair` of the committed candidate is
    /// `Some` (D-34: the recording point sits at the single exit of a real commit). It
    /// records into just the first dictionary whose `mode() == ReadWrite` (D-37; `find`
    /// suffices because `set_dictionaries` has already stably moved ReadWrite
    /// dictionaries to the front, D-39). A recording failure (a sled error, a read-only
    /// filesystem and so on) never blocks the commit (D-35; neither `?` propagation nor
    /// panic unwinding happens).
    ///
    /// Defensive guard (Phase 10, Claude's Discretion): while `self.registration`
    /// is `Some`, this context's own `last_commit` is frozen (the candidate that
    /// was staged right before Ctrl-R, D-179/D-181) and must not be committed or
    /// learned through this path. Word registration writes through
    /// `finish_registration` -> `Dictionary::record_selection` (D-194) instead,
    /// never through here - this keeps D-34/D-37's learning exits at exactly two.
    /// The capi dispatch routes registration-mode keys to `active_mut()`, so this
    /// context's own `flush_last_commit` should never be reachable while
    /// registering; this guard is a defense in depth in case that routing is ever
    /// wrong.
    pub fn flush_last_commit(&mut self) -> bool {
        if self.registration.is_some() {
            return false;
        }
        if let Some(last) = self.last_commit.take() {
            if let Some(candidate) = last.candidates.get(last.index) {
                if let Some((reading, word)) = &candidate.learn_pair {
                    if let Some(dict) = self
                        .dictionaries
                        .iter()
                        .find(|d| d.mode() == DictionaryMode::ReadWrite)
                    {
                        let _ = dict.record_selection(reading, word);
                    }
                }
            } // <- the immutable borrow of self.dictionaries ends here (finding 2)
            self.committed_output = Some(last.text);
            self.preedit.clear();
            true
        } else {
            false
        }
    }

    /// Resets the input context to its initial state
    pub fn reset(&mut self) {
        self.romaji_buffer.clear();
        self.preedit.clear();
        self.state = ConversionState::Input;
        self.candidates.clear();
        self.candidate_index = -1;
        self.committed_output = None;
        // D-06: a focus change, an input method switch or a reset invalidates the last commit.
        self.last_commit = None;
        self.hint_return = None;
        // The whole nested registration session (and any dictionary Arcs it
        // holds) is dropped here, laying the groundwork for D-180 (a later
        // plan handles what happens to a registration session on focus loss).
        self.registration = None;
        // D-231 (Phase 16): a focus change, an input method switch or an explicit reset
        // closes the real-time guide window until the next trigger key.
        self.guide_deadline = None;
        // #9: deleting an entry stops, deleting nothing.
        self.purge = None;
    }

    /// Returns the current conversion state
    pub fn state(&self) -> ConversionState {
        self.state
    }

    // === Word registration (D-167/D-170/D-171/D-172/D-194, Phase 10/12) ===

    /// Returns whether a word-registration session is active (Ctrl-R was
    /// pressed and no Enter has finished it yet)
    pub fn is_registering(&self) -> bool {
        self.registration.is_some()
    }

    /// Returns whether there is a staged candidate to register (D-169's
    /// minimal shape check - Ctrl-R only enters registration in the commit
    /// display state; a finer-grained shape check is a later plan's job)
    pub fn has_staged_candidate(&self) -> bool {
        self.last_commit.is_some()
    }

    /// Returns whether romaji is being typed (the romaji buffer is not empty)
    pub fn has_romaji(&self) -> bool {
        !self.romaji_buffer.is_empty()
    }

    /// Enters word registration (Ctrl-R in the commit display state, D-167)
    ///
    /// Does nothing to this context's own `last_commit` and the rest of its
    /// state (frozen, D-170) - only `registration` becomes `Some`, wrapping a
    /// brand new `SekkaContext` that shares this context's dictionary list
    /// (an `Arc` clone, same order). Refuses (returns `false`, no-op) when
    /// there is no staged candidate or its typed reading is empty (D-169's
    /// minimal check; a finer-grained shape check belongs to a later plan).
    ///
    /// # Returns
    /// true when a registration session was started, false when refused
    pub fn begin_registration(&mut self) -> bool {
        debug_assert!(!self.is_registering());
        let Some(last) = self.last_commit.as_ref() else {
            return false;
        };
        if !last.reading.is_registrable() {
            return false;
        }

        let mut inner = SekkaContext::new();
        inner.dictionaries = self.dictionaries.clone();
        inner.hint_key = self.hint_key;
        inner.sticky_key = self.sticky_key;
        inner.selection_keys = self.selection_keys.clone();

        self.registration = Some(Box::new(RegistrationSession {
            reading: last.reading.clone(),
            inner,
            draft: String::new(),
            cursor: 0,
        }));
        true
    }

    /// Returns the input context that keys, the trigger and candidate
    /// queries should be routed to
    ///
    /// While registering, this recurses to the innermost session's `inner`
    /// (which is itself never registering, since only the innermost step's
    /// `inner` stays a plain, non-registering context - D-171). Outside
    /// registration, returns `self`.
    pub fn active(&self) -> &SekkaContext {
        if let Some(session) = &self.registration {
            session.inner.active()
        } else {
            self
        }
    }

    /// The mutable counterpart of `active` (see its documentation)
    ///
    /// Checked with `is_some()` first (an immutable borrow) so the recursive
    /// call below can take a fresh mutable borrow of `session.inner` - NLL
    /// accepts this shape where borrowing `self.registration` as `&mut`
    /// directly inside the `if let` would not (so clippy's `if let`
    /// suggestion does not compile here).
    #[allow(clippy::unnecessary_unwrap)]
    pub fn active_mut(&mut self) -> &mut SekkaContext {
        if self.registration.is_some() {
            self.registration.as_mut().unwrap().inner.active_mut()
        } else {
            self
        }
    }

    /// Finishes word registration (Enter, D-172/D-176)
    ///
    /// Not registering: no-op, returns false. Otherwise: if this step's own
    /// `inner` is itself still registering, delegates to its
    /// `finish_registration` (only the innermost step ever actually finishes
    /// first, D-171). When this step *is* the innermost: confirms whatever
    /// `inner` currently shows (the selected candidate during reselection,
    /// D-172), commits it (or the raw romaji as-is when nothing was staged,
    /// D-176), inserts whatever came out into `draft` at the cursor (exactly
    /// where it was shown). An empty `draft` after
    /// that (REG-05 - nothing was ever typed) leaves the session in place and
    /// returns false, so an empty Enter does not silently exit registration.
    /// For an okuri-ari reading the okurigana `draft` ends with is removed
    /// first (`TypedReading::registration_of`); a `draft` that was nothing
    /// but okurigana is treated as empty. The stem is recorded under the
    /// okuri-ari key and the stem plus the typed okurigana is committed.
    /// Otherwise this step is consumed: the reading/word pair is recorded
    /// into the first `ReadWrite` dictionary with the same `record_selection`
    /// as an ordinary commit (D-194, Phase 12; v1.3's D-182 was a separate
    /// "maximum + 1" write), that dictionary is
    /// asked to `save()` immediately (Claude's Discretion - persist a
    /// registration right away rather than waiting for an explicit save
    /// request), this context's own frozen candidate is discarded without
    /// being committed or learned (`discard_staged`), and the registered word
    /// becomes this context's committed output (D-172: only the outermost
    /// step's Enter ever reaches the application, because only the outermost
    /// step calls `poll_output`/its `committed_output` is what capi reads).
    /// Both the `record_selection` and the `save` failure are ignored
    /// (D-35: a recording failure never blocks the commit, the same
    /// discipline as `flush_last_commit`).
    ///
    /// # Returns
    /// true when a step finished (an Enter was consumed), false when there
    /// was nothing to register (REG-05) or nothing was registering at all
    pub fn finish_registration(&mut self) -> bool {
        let Some(session) = self.registration.as_mut() else {
            return false;
        };

        if session.inner.is_registering() {
            return session.inner.finish_registration();
        }

        session.inner.confirm();
        session.inner.commit_raw_romaji();
        if let Some(text) = session.inner.poll_output() {
            session.insert_at_cursor(&text);
        }

        let Some((key, word, output)) = session.reading.registration_of(&session.draft) else {
            return false;
        };
        self.registration = None;

        if let Some(dict) = self
            .dictionaries
            .iter()
            .find(|d| d.mode() == DictionaryMode::ReadWrite)
        {
            if dict.record_selection(&key, &word).is_ok() {
                let _ = dict.save();
            }
        }

        self.discard_staged();
        self.committed_output = Some(output);
        true
    }

    /// Cancels word registration (Esc/C-g outside the inner candidate
    /// window, D-174/D-179)
    ///
    /// D-179 — this context's own state was frozen at Ctrl-R, so dropping
    /// the step returns exactly to the state before Ctrl-R (the same staged
    /// candidate, or the same reselection window with the same index);
    /// nothing is registered or committed; the dropped inner step is never
    /// flushed, so its staged candidate is never learned.
    ///
    /// Not registering: no-op, returns false. When this step's own `inner`
    /// is itself still registering, delegates to its `cancel_registration`
    /// so only the innermost step is cancelled (D-171 — the same
    /// "innermost step first" delegation as `finish_registration`).
    /// Otherwise (this step is the innermost): drops the session, which is
    /// all that is needed since `begin_registration` never touched this
    /// context's own `last_commit`/`state`/`candidates`/`candidate_index`/
    /// `preedit` in the first place (D-170: frozen at the moment Ctrl-R was
    /// pressed).
    ///
    /// # Returns
    /// true when a step was cancelled, false when nothing was registering
    pub fn cancel_registration(&mut self) -> bool {
        let Some(session) = self.registration.as_mut() else {
            return false;
        };

        if session.inner.is_registering() {
            return session.inner.cancel_registration();
        }

        self.registration = None;
        true
    }

    /// Discards the candidate that was staged right before Ctrl-R, without
    /// committing or learning it (D-179/D-181's prerequisite: a candidate
    /// that was on-screen when registration began is neither committed nor
    /// recorded once registration finishes or is cancelled). Deliberately
    /// does not go through `flush_last_commit` - that path commits and learns.
    fn discard_staged(&mut self) {
        self.last_commit = None;
        self.hint_return = None;
        self.state = ConversionState::Input;
        self.candidates.clear();
        self.candidate_index = -1;
        self.preedit.clear();
    }

    /// Commits what the application shows before an explicit reset or an
    /// input method switch (D-15 / D-181)
    ///
    /// `SekkaState::reset(true)` calls this instead of `finalize_staged`'s
    /// former dual role (fcitx5-sekka's own C++ wiring). During word
    /// registration, the application's input position shows only the
    /// outermost step's reading (D-170), so exactly that is committed and
    /// every step - nested or not - is discarded: the word being assembled
    /// and the candidate staged before Ctrl-R are neither committed nor
    /// registered, and nothing is learned. Outside registration this is
    /// `finalize_staged` (D-15), after a hint typed after Ctrl-J has put back
    /// the candidate shown before its hint key (M021). A real focus loss (D-14/D-180)
    /// never calls this - `reset()` runs instead, which discards the
    /// registration session the same way but commits nothing at all.
    pub fn finalize_for_reset(&mut self) {
        match self.registration.take() {
            Some(session) => {
                self.discard_staged();
                self.committed_output = Some(session.reading.kana);
            }
            None => {
                // M021: a hint typed after Ctrl-J commits the candidate shown
                // before the hint key.
                self.cancel_hint();
                self.finalize_staged();
            }
        }
    }

    /// Pulls whatever the active registration step just committed up into
    /// this context's `draft` (REG-02)
    ///
    /// Called once per key event by capi, after routing the key to
    /// `active_mut()`. Walks from the outermost registration step down: each
    /// step first lets its own (possibly still-registering) `inner` absorb
    /// its own output, then polls `inner.poll_output()` into its own `draft`
    /// at that step's own cursor (moving the cursor past it).
    /// This is what keeps an inner step's commits from ever reaching the
    /// application directly (REG-02) - and, once an inner step finishes via
    /// `finish_registration`, what carries its now-registered word up into
    /// its parent's `draft` too (D-171). A no-op outside registration.
    pub fn absorb_registration_output(&mut self) {
        if let Some(session) = self.registration.as_mut() {
            session.inner.absorb_registration_output();
            if let Some(text) = session.inner.poll_output() {
                session.insert_at_cursor(&text);
            }
        }
    }

    /// Deletes the character before the cursor in the innermost registration
    /// step's word (D-175)
    ///
    /// The word being assembled stands in for the application: a BackSpace
    /// that the empty inner step did not consume (`route_key` on
    /// `active_mut()` returned 0) deletes the character before the cursor
    /// instead, and the cursor moves back by one. At the start of the word
    /// this does nothing. It is
    /// a plain string that keeps no per-word original romaji - unlike
    /// `SekkaContext::backspace`, there is nothing to revert to, only a
    /// character to drop. Recurses to the innermost step exactly like
    /// `active`/`active_mut` (D-171).
    ///
    /// # Returns
    /// true when a character was deleted from the innermost step's `draft`,
    /// false when not registering or the cursor was already at the start
    pub fn pop_registration_draft(&mut self) -> bool {
        let Some(session) = self.registration.as_mut() else {
            return false;
        };
        if session.inner.is_registering() {
            return session.inner.pop_registration_draft();
        }
        if session.cursor == 0 {
            return false;
        }
        session.cursor -= 1;
        let at = session.cursor_byte();
        session.draft.remove(at);
        true
    }

    /// Deletes the character after the cursor in the innermost registration
    /// step's word (Delete)
    ///
    /// Acts only while the innermost step's own `inner` shows nothing (no
    /// romaji being typed, no staged candidate, no candidate window);
    /// otherwise nothing changes and nothing is confirmed here. The Delete key
    /// itself never reaches this with a busy `inner`: capi's
    /// `handle_registration_key` commits what `inner` shows into the word at
    /// the cursor first. At the end of the word this does nothing. The cursor
    /// does not move.
    ///
    /// # Returns
    /// true when a character was deleted, false otherwise (not registering,
    /// the inner step is busy, or the cursor was at the end)
    pub fn delete_registration_draft_forward(&mut self) -> bool {
        let Some(session) = self.registration.as_mut() else {
            return false;
        };
        if session.inner.is_registering() {
            return session.inner.delete_registration_draft_forward();
        }
        if !session.inner_is_idle() {
            return false;
        }
        let at = session.cursor_byte();
        if at == session.draft.len() {
            return false;
        }
        session.draft.remove(at);
        true
    }

    /// Moves the cursor inside the innermost registration step's word
    /// (Left/Right/Home/End)
    ///
    /// Acts only while the innermost step's own `inner` shows nothing (no
    /// romaji being typed, no staged candidate, no candidate window);
    /// otherwise nothing changes and nothing is confirmed here. The cursor
    /// keys themselves never reach this with a busy `inner`: capi's
    /// `handle_registration_key` commits what `inner` shows into the word at
    /// the cursor first. Left at the start, Right at the end, and Home/End
    /// when already there change nothing.
    ///
    /// # Returns
    /// true when the cursor moved, false otherwise
    pub fn move_registration_cursor(&mut self, motion: RegistrationCursorMove) -> bool {
        let Some(session) = self.registration.as_mut() else {
            return false;
        };
        if session.inner.is_registering() {
            return session.inner.move_registration_cursor(motion);
        }
        if !session.inner_is_idle() {
            return false;
        }
        let len = session.draft.chars().count();
        let target = match motion {
            RegistrationCursorMove::Left => session.cursor.saturating_sub(1),
            RegistrationCursorMove::Right => (session.cursor + 1).min(len),
            RegistrationCursorMove::Home => 0,
            RegistrationCursorMove::End => len,
        };
        let moved = target != session.cursor;
        session.cursor = target;
        moved
    }

    /// Inserts a character into the innermost registration step's word at
    /// its cursor (D-177)
    ///
    /// A printable key that would reach the application outside
    /// registration (the inner step had nothing to commit it with, so
    /// `route_key` on `active_mut()` returned 0) goes into the word at the
    /// cursor instead, and the cursor moves past it - even when the innermost step's own buffer is empty (the
    /// registration-mode counterpart of `commit_with_trailing_char`'s D-158,
    /// but always inserting since there is no per-key commit to attach to
    /// here). Recurses to the innermost step exactly like `active`/
    /// `active_mut` (D-171).
    ///
    /// # Returns
    /// true when `ch` was inserted into the innermost step's `draft`, false
    /// when not registering
    pub fn push_registration_draft(&mut self, ch: char) -> bool {
        let Some(session) = self.registration.as_mut() else {
            return false;
        };
        if session.inner.is_registering() {
            return session.inner.push_registration_draft(ch);
        }
        let mut buf = [0u8; 4];
        session.insert_at_cursor(ch.encode_utf8(&mut buf));
        true
    }

    /// The outermost registration step's typed reading, for the application
    /// input position (client preedit, D-170) - `None` outside registration
    pub fn registration_reading(&self) -> Option<&str> {
        self.registration
            .as_ref()
            .map(|session| session.reading.shown.as_str())
    }

    /// The registration popup's label (D-170/D-171): every **nested** step's
    /// reading (second level and deeper - the outermost step's own reading is
    /// shown separately, in the application's input position via
    /// `registration_reading`, not repeated here) from the outside in, each
    /// followed by a half-width space, then `REGISTRATION_LABEL` ("登録 ").
    /// A single-step registration ("Sekka C-j C-r") is just `"登録 "`; a step
    /// nested inside another (recursively registering the word for an inner
    /// reading) prefixes the intervening reading(s) first. `None` outside
    /// registration.
    pub fn registration_prompt(&self) -> Option<String> {
        let session = self.registration.as_ref()?;
        let mut prompt = String::new();
        let mut current = session.inner.registration.as_ref();
        while let Some(inner_session) = current {
            prompt.push_str(&inner_session.reading.shown);
            prompt.push(' ');
            current = inner_session.inner.registration.as_ref();
        }
        prompt.push_str(REGISTRATION_LABEL);
        Some(prompt)
    }

    /// The word being assembled in the innermost registration step (D-171):
    /// the innermost step's `draft` before its cursor, then its `inner`'s
    /// current preedit (the candidate on screen, or the romaji buffer while
    /// typing), then the rest of `draft` after the cursor. An outer step's
    /// own in-progress word is deliberately not shown - only the innermost
    /// step's is (D-171). `None` outside registration.
    pub fn registration_word(&self) -> Option<String> {
        let current = self.innermost_registration()?;
        let (before, after) = current.draft.split_at(current.cursor_byte());
        Some(format!(
            "{}{}{}",
            before,
            current.inner.get_preedit(),
            after
        ))
    }

    /// The display cursor inside `registration_word()`, as a UTF-8 byte
    /// offset: right after the part of the innermost step's `draft` before
    /// its cursor and its `inner`'s current preedit. `None` outside
    /// registration.
    pub fn registration_cursor_byte_pos(&self) -> Option<usize> {
        let current = self.innermost_registration()?;
        Some(current.cursor_byte() + current.inner.get_preedit().len())
    }

    /// Where the innermost step's own preedit starts inside
    /// `registration_word()`, as a UTF-8 byte offset (#7): the part of the
    /// word from here to `registration_cursor_byte_pos()` is what is being
    /// typed or converted right now, the rest is already assembled. `None`
    /// outside registration.
    pub fn registration_segment_start_byte(&self) -> Option<usize> {
        Some(self.innermost_registration()?.cursor_byte())
    }

    /// The innermost registration step, `None` outside registration
    fn innermost_registration(&self) -> Option<&RegistrationSession> {
        let mut current = self.registration.as_ref()?;
        while let Some(inner_session) = current.inner.registration.as_ref() {
            current = inner_session;
        }
        Some(current)
    }

    // === Real-time guide (GUIDE-01 to GUIDE-04, Phase 16) ===

    /// Restarts the real-time guide window from now (D-230): the guide stays on for
    /// `GUIDE_WINDOW` after the last trigger key.
    pub fn extend_guide(&mut self) {
        self.extend_guide_at(Instant::now());
    }

    /// Restarts the real-time guide window from `now`.
    ///
    /// The clock is a plain argument only so that unit tests can place the 30-second
    /// boundary exactly without sleeping; it is deliberately not exposed through the
    /// C ABI or any setting (D-233).
    pub fn extend_guide_at(&mut self, now: Instant) {
        self.guide_deadline = Some(now + GUIDE_WINDOW);
    }

    /// Closes the real-time guide window until the next trigger key.
    ///
    /// Ctrl-G calls this in every state (D-231); the key's own effect (commit and
    /// forward, cancel, nothing) is decided elsewhere and is not touched here.
    pub fn stop_guide(&mut self) {
        self.guide_deadline = None;
    }

    /// How much of the guide window is left at `now`, or `None` when the window was
    /// never opened or is over. The deadline itself is already outside the window,
    /// so a remaining time of exactly zero is `None`.
    pub fn guide_remaining_at(&self, now: Instant) -> Option<Duration> {
        self.guide_deadline
            .and_then(|deadline| deadline.checked_duration_since(now))
            .filter(|left| !left.is_zero())
    }

    /// The real-time guide text at `now`: the first candidate Ctrl-J would stage for
    /// what is typed so far, wrapped in `[` `]` (GUIDE-01 / D-232), or `None` when
    /// nothing is to be shown.
    ///
    /// `None` outside the window, in the commit display (Ctrl-J just staged a
    /// candidate), while reselecting and while registering a word (GUIDE-04 / D-232),
    /// and when nothing is left to convert. A held `/` at the head of the buffer is
    /// dropped exactly once, like `convert_and_stage` does (D-221). It goes through
    /// the same `build_candidate_list_for` as Ctrl-J, takes `&self` and never records
    /// learning, so computing it changes nothing.
    pub fn guide_text_at(&self, now: Instant) -> Option<String> {
        self.guide_remaining_at(now)?;
        if self.registration.is_some()
            || self.state != ConversionState::Input
            || self.last_commit.is_some()
        {
            return None;
        }
        // Without dropping the held `/` the input would fall into the symbol branch.
        let without_slash = self.romaji_buffer.strip_prefix('/');
        let typed = without_slash.unwrap_or(&self.romaji_buffer);
        if typed.is_empty() {
            return None;
        }
        let built = self.build_conversion(typed);
        let first = built.candidates.first()?;
        Some(format!("[{}]", first.display))
    }

    // === Always-on real-time guide ===

    /// Records that a key reached this context at `now`
    ///
    /// The C ABI calls this for every key press and every trigger, whether or not
    /// the key is consumed. The clock is a plain argument so that unit tests can
    /// place the settle boundary exactly without sleeping.
    pub fn note_key_at(&mut self, now: Instant) {
        self.last_key_at = Some(now);
    }

    /// The romaji the guide is about: the buffer without a held `/` at its head,
    /// or `None` when no guide is shown (registering a word, the commit display,
    /// reselecting, nothing typed)
    fn guide_input(&self) -> Option<&str> {
        if self.registration.is_some()
            || self.state != ConversionState::Input
            || self.last_commit.is_some()
        {
            return None;
        }
        // Without dropping the held `/` the input would fall into the symbol branch.
        let typed = self
            .romaji_buffer
            .strip_prefix('/')
            .unwrap_or(&self.romaji_buffer);
        (!typed.is_empty()).then_some(typed)
    }

    /// The guide for `typed`: the first candidate Ctrl-J would stage, as it is
    /// (without the `[` `]` of [`live_guide_at`](Self::live_guide_at)), or `None`
    /// when there is none or when it is only the typed letters in another width
    /// (Ctrl-J would change nothing worth seeing)
    fn guide_for(&self, typed: &str) -> Option<String> {
        if typed.is_empty() {
            return None;
        }
        let built = self.build_conversion(typed);
        let first = built.candidates.first()?;
        if matches!(
            first.kind,
            CandidateKind::AlphabetZenkaku | CandidateKind::AlphabetHankaku
        ) {
            return None;
        }
        Some(first.display.clone())
    }

    /// Whether the typing has stopped long enough at `now` for a waiting
    /// consonant to show its own result
    fn guide_settled_at(&self, now: Instant) -> bool {
        match self.last_key_at {
            Some(at) => now.saturating_duration_since(at) >= GUIDE_SETTLE,
            None => true,
        }
    }

    /// The always-on guide at `now`
    ///
    /// No window: it is shown whenever something is typed, except while
    /// registering a word, in the commit display and while reselecting. When the
    /// romaji ends complete (a vowel, or a trailing `n`) or can no longer be romaji,
    /// it is what Ctrl-J would stage now. While a consonant waits for its vowel it
    /// is the guide of the input without that consonant (`koreh` shows the guide
    /// of `kore`), until the typing has stopped for `GUIDE_SETTLE`; then it is
    /// what Ctrl-J would stage now ([`settled_guide`](Self::settled_guide)). A
    /// first candidate that is only the typed letters in another width is not
    /// shown. Takes `&self` and records no learning, so computing it changes
    /// nothing.
    pub fn live_guide_at(&self, now: Instant) -> Option<String> {
        self.live_guide_text_at(now).map(|text| format!("[{text}]"))
    }

    /// The always-on guide at `now` without the `[` `]` around it: the same as
    /// [`live_guide_at`](Self::live_guide_at) otherwise
    pub fn live_guide_text_at(&self, now: Instant) -> Option<String> {
        let typed = self.guide_input()?;
        match crate::romaji::complete_prefix(typed) {
            Some(held) if !self.guide_settled_at(now) => self.guide_for(held),
            _ => self.guide_for(typed),
        }
    }

    /// What the always-on guide shows once the typing stops: what Ctrl-J would
    /// stage for the input as it is (the same rules as
    /// [`live_guide_at`](Self::live_guide_at))
    pub fn settled_guide(&self) -> Option<String> {
        self.settled_guide_text().map(|text| format!("[{text}]"))
    }

    /// What the always-on guide shows once the typing stops, without the `[` `]`
    /// around it: the same as [`settled_guide`](Self::settled_guide) otherwise
    pub fn settled_guide_text(&self) -> Option<String> {
        self.guide_for(self.guide_input()?)
    }

    /// How long from `now` until the always-on guide may change without a key,
    /// or `None` when it will not (no consonant waiting, or the wait is over)
    pub fn live_guide_change_at(&self, now: Instant) -> Option<Duration> {
        let typed = self.guide_input()?;
        crate::romaji::complete_prefix(typed)?;
        let at = self.last_key_at?;
        (at + GUIDE_SETTLE)
            .checked_duration_since(now)
            .filter(|left| !left.is_zero())
    }

    /// A copy of this context for answering "what would this key do" without
    /// doing it (the key query of the C ABI)
    ///
    /// Everything is copied: the romaji, the preedit, the candidates, the staged
    /// candidate, the committed output not yet taken, the guide window, the
    /// hint and selection keys and every word-registration step. The dictionaries
    /// are shared for reading only (`NoLearningDictionary`), so a key run on the
    /// copy commits and learns only inside the copy: the user dictionary is
    /// never written, and this context does not change.
    // The dictionary list is `Vec<Arc<dyn Dictionary>>`, whose trait objects are
    // not `Send`/`Sync` either; the wrapper only joins that existing list.
    #[allow(clippy::arc_with_non_send_sync)]
    pub(crate) fn fork_without_learning(&self) -> SekkaContext {
        SekkaContext {
            romaji_buffer: self.romaji_buffer.clone(),
            preedit: self.preedit.clone(),
            state: self.state,
            candidates: self.candidates.clone(),
            candidate_index: self.candidate_index,
            dictionaries: self
                .dictionaries
                .iter()
                .map(|dict| {
                    Arc::new(NoLearningDictionary {
                        inner: Arc::clone(dict),
                    }) as Arc<dyn Dictionary>
                })
                .collect(),
            committed_output: self.committed_output.clone(),
            last_commit: self.last_commit.clone(),
            registration: self.registration.as_ref().map(|session| {
                Box::new(RegistrationSession {
                    reading: session.reading.clone(),
                    inner: session.inner.fork_without_learning(),
                    draft: session.draft.clone(),
                    cursor: session.cursor,
                })
            }),
            guide_deadline: self.guide_deadline,
            last_key_at: self.last_key_at,
            hint_key: self.hint_key,
            sticky_key: self.sticky_key,
            selection_keys: self.selection_keys.clone(),
            hint_return: self.hint_return.clone(),
            purge: self.purge.clone(),
        }
    }

    // === Deleting a dictionary entry (#9) ===

    /// Starts deleting a dictionary entry (Ctrl-X, #9)
    ///
    /// In the candidate window it waits for the selection key of the
    /// candidate to delete (`pick_purge_target`). On the staged first
    /// candidate (no romaji typed, no hint after Ctrl-J) it asks about that
    /// candidate at once. A candidate that no dictionary gave (hiragana,
    /// katakana, the alphabet, a number) is not asked about: a notice says so.
    /// Returns false, changing nothing, anywhere else; the key then keeps its
    /// usual handling.
    pub fn begin_purge(&mut self) -> bool {
        if self.state == ConversionState::Selecting {
            self.purge = Some(Purge::Picking);
            return true;
        }
        if self.state != ConversionState::Input
            || !self.romaji_buffer.is_empty()
            || self.hint_return.is_some()
        {
            return false;
        }
        let Some(index) = self.last_commit.as_ref().map(|last| last.index) else {
            return false;
        };
        self.ask_purge(index);
        true
    }

    /// Whether Ctrl-X is waiting for a selection key or for Enter / Esc (#9)
    ///
    /// While true, every key goes to the deletion (`pick_purge_target`,
    /// `confirm_purge`, `cancel_purge` and the page moves); a notice left
    /// after it does not count.
    pub fn is_purging(&self) -> bool {
        matches!(
            self.purge,
            Some(Purge::Picking) | Some(Purge::Confirming { .. })
        )
    }

    /// Whether Ctrl-X is waiting for the selection key of the candidate to
    /// delete (#9)
    pub fn is_picking_purge_target(&self) -> bool {
        self.purge == Some(Purge::Picking)
    }

    /// Names the candidate to delete with a selection key (#9)
    ///
    /// While picking, `ch` picks the candidate at its position on the shown
    /// page, as `select_by_label` does, and the deletion asks about it. A
    /// position with no candidate changes nothing. Returns false when not
    /// picking or `ch` is not a selection key.
    pub fn pick_purge_target(&mut self, ch: char) -> bool {
        if !self.is_picking_purge_target() {
            return false;
        }
        let Some(position) = self.selection_keys.iter().position(|&k| k == ch) else {
            return false;
        };
        let target = self.page_start() + position;
        if target < self.candidates.len() {
            self.ask_purge(target);
        }
        true
    }

    /// Stops deleting, deleting nothing (Esc / Ctrl-G, #9)
    ///
    /// The candidate window or the staged candidate stays as it was. Returns
    /// false when not picking or asking.
    pub fn cancel_purge(&mut self) -> bool {
        if !self.is_purging() {
            return false;
        }
        self.purge = None;
        true
    }

    /// Clears the notice left by the last Ctrl-X (#9)
    ///
    /// Called for every key before it is handled, so the notice stays until
    /// the next key. Picking and asking are left as they are.
    pub fn clear_purge_notice(&mut self) {
        if matches!(self.purge, Some(Purge::Notice(_))) {
            self.purge = None;
        }
    }

    /// The line about deleting an entry (#9), or `None`
    ///
    /// For the frontend to show above the input, as the registration prompt
    /// is: the request for a selection key, the question about the candidate,
    /// or what the last Ctrl-X did.
    pub fn purge_prompt(&self) -> Option<String> {
        match self.purge.as_ref()? {
            Purge::Picking => Some(format!("{PURGE_LABEL}消す候補のキーを押す（Esc: やめる）")),
            Purge::Confirming { index } => {
                let candidate = self.shown_candidates().get(*index)?;
                Some(format!(
                    "{PURGE_LABEL}{}を辞書から消す？（Enter: 消す／Esc: やめる）",
                    purge_target_text(candidate)
                ))
            }
            Purge::Notice(text) => Some(text.clone()),
        }
    }

    /// Deletes the candidate being asked about (Enter, #9)
    ///
    /// The word goes out of the first writable dictionary (`Dictionary::purge`),
    /// and is hidden there too when a read-only dictionary (the master
    /// dictionary) has it, so it does not come back from there. Every
    /// candidate of that reading and word then leaves the lists on screen and
    /// the conversion goes on: the staged candidate becomes the first one
    /// left, and the candidate window stays on the same page. The notice says
    /// what happened, a failure included. Returns false when not asking.
    pub fn confirm_purge(&mut self) -> bool {
        let Some(Purge::Confirming { index }) = self.purge else {
            return false;
        };
        let Some(candidate) = self.shown_candidates().get(index).cloned() else {
            self.purge = None;
            return true;
        };
        let Some((reading, word)) = candidate.learn_pair.clone() else {
            self.purge = None;
            return true;
        };
        let hide = self.dictionaries.iter().any(|dict| {
            dict.mode() != DictionaryMode::ReadWrite
                && dict
                    .lookup(&reading)
                    .is_ok_and(|entries| entries.iter().any(|e| e.word == word))
        });
        let result = match self
            .dictionaries
            .iter()
            .find(|d| d.mode() == DictionaryMode::ReadWrite)
        {
            Some(dict) => dict.purge(&reading, &word, hide),
            None => Err(DictError::ReadOnlyViolation),
        };
        let target = purge_target_text(&candidate);
        let notice = match result {
            Ok(()) => {
                self.drop_purged(&reading, &word, index);
                format!("{PURGE_LABEL}{target}を辞書から消した")
            }
            Err(DictError::ReadOnlyViolation) => {
                format!("{PURGE_LABEL}{target}を消せない（書き込めるユーザー辞書が無い）")
            }
            Err(_) => format!("{PURGE_LABEL}{target}を消せなかった（ユーザー辞書のエラー）"),
        };
        self.purge = Some(Purge::Notice(notice));
        true
    }

    /// Asks about deleting the candidate at `index` of the list on screen, or
    /// leaves a notice when no dictionary gave it (#9)
    fn ask_purge(&mut self, index: usize) {
        let Some(candidate) = self.shown_candidates().get(index) else {
            return;
        };
        self.purge = Some(if candidate.learn_pair.is_some() {
            Purge::Confirming { index }
        } else {
            Purge::Notice(format!(
                "{PURGE_LABEL}{}は辞書の語ではないので消せない",
                candidate.display
            ))
        });
    }

    /// The candidate list on screen: the candidate window's list while
    /// Selecting, the staged list otherwise (#9)
    fn shown_candidates(&self) -> &[Candidate] {
        if self.state == ConversionState::Selecting {
            &self.candidates
        } else {
            self.last_commit
                .as_ref()
                .map_or(&[], |last| last.candidates.as_slice())
        }
    }

    /// Takes every candidate of `reading` and `word` out of the lists on
    /// screen after it was deleted at `index` (#9)
    ///
    /// The staged list (and the list before a hint narrowed it) loses them;
    /// when the staged candidate itself went, the first candidate left is
    /// staged. In the candidate window the selection stays on the same page,
    /// on the candidate that took the deleted one's place when that was the
    /// selected one. When nothing is left at all, the romaji goes back to the
    /// preedit as it was typed.
    fn drop_purged(&mut self, reading: &str, word: &str, index: usize) {
        let is_purged = |c: &Candidate| {
            c.learn_pair
                .as_ref()
                .is_some_and(|(r, w)| r == reading && w == word)
        };
        if self.state == ConversionState::Selecting {
            let selected = self.candidate_index.max(0) as usize;
            let removed_before = self.candidates[..selected.min(self.candidates.len())]
                .iter()
                .filter(|c| is_purged(c))
                .count();
            self.candidates.retain(|c| !is_purged(c));
            let mut next = if selected == index {
                index - removed_before.min(index)
            } else {
                selected - removed_before
            };
            if next >= self.candidates.len() {
                next = self.candidates.len().saturating_sub(1);
            }
            self.candidate_index = next as i32;
        }
        let mut emptied = false;
        if let Some(last) = self.last_commit.as_mut() {
            let staged_went = last.candidates.get(last.index).is_some_and(&is_purged);
            let removed_before = last.candidates[..last.index.min(last.candidates.len())]
                .iter()
                .filter(|c| is_purged(c))
                .count();
            last.candidates.retain(|c| !is_purged(c));
            if let Some(unnarrowed) = last.unnarrowed.as_mut() {
                unnarrowed.retain(|c| !is_purged(c));
            }
            if last.candidates.is_empty() {
                emptied = true;
            } else {
                last.index = if staged_went {
                    0
                } else {
                    last.index - removed_before
                };
                last.text = last.candidates[last.index].display.clone();
            }
        }
        if emptied {
            if let Some(last) = self.last_commit.take() {
                self.romaji_buffer = last.raw_romaji;
            }
            self.state = ConversionState::Input;
            self.candidates.clear();
            self.candidate_index = -1;
            self.preedit = self.romaji_buffer.clone();
            return;
        }
        if self.state == ConversionState::Selecting {
            if self.candidates.is_empty() {
                self.cancel();
            } else {
                self.update_preedit_from_candidate();
            }
        } else if let Some(last) = &self.last_commit {
            self.preedit = last.text.clone();
        }
    }

    /// Adds a dictionary
    ///
    /// A dictionary can be shared by several contexts.
    pub fn add_dictionary(&mut self, dict: Arc<dyn Dictionary>) {
        self.dictionaries.push(dict);
    }

    /// Replaces the dictionary list
    ///
    /// Stably moves dictionaries whose `mode() == ReadWrite` to the front (D-39). The
    /// sort is stable, so the relative order within one mode stays exactly as the caller
    /// passed it. This guarantees here, rather than leaving it to the caller, the
    /// assumption that "the user dictionary is at the head of the dictionary list" that
    /// branches 4 and 6 (the paths that do not go through `sort_candidates`) depend on
    /// (D-38 Pitfall 3).
    pub fn set_dictionaries(&mut self, mut dicts: Vec<Arc<dyn Dictionary>>) {
        dicts.sort_by_key(|d| d.mode() != DictionaryMode::ReadWrite);
        self.dictionaries = dicts;
    }

    /// Tells every dictionary it holds to save (D-102)
    ///
    /// Returns the first error if any of them fails (while still trying to save the
    /// others). Returns `Ok(())` when no dictionary is set (a no-op).
    pub fn save_dictionaries(&self) -> Result<(), DictError> {
        let mut first_err = None;
        for dict in &self.dictionaries {
            if let Err(e) = dict.save() {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Selects the next candidate, one step at a time
    ///
    /// The keys of the candidate window move by page (`next_page`, M013); this
    /// single step is what a candidate click walks with
    /// (`sekka_context_select_candidate`).
    pub fn next_candidate(&mut self) {
        if self.state != ConversionState::Selecting || self.candidates.is_empty() {
            return;
        }
        let max_index = self.candidates.len() as i32 - 1;
        if self.candidate_index < max_index {
            self.candidate_index += 1;
        } else {
            // Wrap to the start when going past the end.
            self.candidate_index = 0;
        }
        self.update_preedit_from_candidate();
    }

    /// Selects the previous candidate, one step at a time (see `next_candidate`)
    pub fn prev_candidate(&mut self) {
        if self.state != ConversionState::Selecting || self.candidates.is_empty() {
            return;
        }
        if self.candidate_index > 0 {
            self.candidate_index -= 1;
        } else {
            // Wrap to the end when going past the start.
            self.candidate_index = self.candidates.len() as i32 - 1;
        }
        self.update_preedit_from_candidate();
    }

    /// The index of the first candidate on the page the selected candidate is on
    /// (M013)
    fn page_start(&self) -> usize {
        let index = self.candidate_index.max(0) as usize;
        let size = self.page_size();
        (index / size) * size
    }

    /// Selects the head of the next page of the candidate window (the trigger,
    /// Ctrl-J and Ctrl-N during reselection, M013)
    ///
    /// Past the last page it wraps to the first page; with a single page it
    /// selects the head of that page. Nothing is committed and nothing is sent
    /// to the application. Does nothing outside the Selecting state.
    pub fn next_page(&mut self) {
        if self.state != ConversionState::Selecting || self.candidates.is_empty() {
            return;
        }
        let next = self.page_start() + self.page_size();
        self.candidate_index = if next < self.candidates.len() {
            next as i32
        } else {
            0
        };
        self.update_preedit_from_candidate();
    }

    /// Selects the head of the previous page of the candidate window (Ctrl-P
    /// during reselection, M013)
    ///
    /// Before the first page it wraps to the last page; with a single page it
    /// selects the head of that page. Nothing is committed and nothing is sent
    /// to the application. Does nothing outside the Selecting state.
    pub fn prev_page(&mut self) {
        if self.state != ConversionState::Selecting || self.candidates.is_empty() {
            return;
        }
        let size = self.page_size();
        let start = self.page_start();
        self.candidate_index = if start >= size {
            (start - size) as i32
        } else {
            (((self.candidates.len() - 1) / size) * size) as i32
        };
        self.update_preedit_from_candidate();
    }

    /// Commits the candidate a selection key picks on the shown page (M013)
    ///
    /// When `ch` is one of the selection keys, the candidate at that key's
    /// position on the page of the selected candidate is selected and committed
    /// right away (`finalize_staged`, learning as any commit). When the page has
    /// no candidate at that position nothing changes. Either way the key is
    /// consumed and true is returned. False (nothing changes) when `ch` is not a
    /// selection key or outside the Selecting state.
    pub fn select_by_label(&mut self, ch: char) -> bool {
        if self.state != ConversionState::Selecting {
            return false;
        }
        let Some(position) = self.selection_keys.iter().position(|&k| k == ch) else {
            return false;
        };
        let target = self.page_start() + position;
        if target < self.candidates.len() {
            self.candidate_index = target as i32;
            self.update_preedit_from_candidate();
            self.finalize_staged();
        }
        true
    }

    /// Moves the candidate selected during reselection into the commit display state
    /// (revised D-08)
    ///
    /// Nothing is sent to the application yet. It updates `last_commit` with the confirmed
    /// string and the whole candidate list, so a second Ctrl-J from the commit display
    /// state can reselect starting from this choice (D-06).
    pub fn confirm(&mut self) {
        if self.state != ConversionState::Selecting {
            return;
        }

        let index = if self.candidate_index >= 0
            && (self.candidate_index as usize) < self.candidates.len()
        {
            self.candidate_index as usize
        } else {
            // Confirm the first candidate when nothing is selected.
            0
        };

        let output = if !self.candidates.is_empty() {
            self.candidates[index].display.clone()
        } else {
            String::new()
        };

        // D-160: carry over the original romaji from the last_commit that was
        // active before reselection began (`begin_reselect` clones its candidates
        // but never takes `last_commit`, so it is still Some here). A word
        // confirmed during reselection must revert to the same romaji as the
        // word it replaced. D-168 (Phase 10): the typed reading is carried over
        // the same way, so a word confirmed during reselection still registers
        // under the reading the user originally typed.
        let taken = self.last_commit.take();
        let raw_romaji = taken
            .as_ref()
            .map(|last| last.raw_romaji.clone())
            .unwrap_or_default();
        let (reading, unnarrowed) = taken
            .map(|last| (last.reading, last.unnarrowed))
            .unwrap_or_default();

        self.preedit = output.clone();
        self.last_commit = Some(LastCommit {
            text: output,
            candidates: std::mem::take(&mut self.candidates),
            index,
            raw_romaji,
            reading,
            unnarrowed,
        });
        debug_assert!(
            self.last_commit.is_none() || self.romaji_buffer.is_empty(),
            "the romaji buffer is empty in the commit display state (revised D-08)"
        );

        self.romaji_buffer.clear();
        self.state = ConversionState::Input;
        self.candidates.clear();
        self.candidate_index = -1;
    }

    /// Cancels reselection and puts the original first candidate back in the preedit
    /// (Esc; the meaning changed in D-19)
    ///
    /// With the deferred commit, nothing has ever been sent to the application, so it is
    /// enough to put the original string of `last_commit` back into the preedit (no
    /// re-commit is needed). `last_commit` itself is left unchanged, so a second Ctrl-J
    /// right after cancelling can reselect again.
    pub fn cancel(&mut self) {
        if self.state != ConversionState::Selecting {
            return;
        }

        if let Some(last) = &self.last_commit {
            self.preedit = last.text.clone();
        }

        self.state = ConversionState::Input;
        self.candidates.clear();
        self.candidate_index = -1;
        debug_assert!(
            self.last_commit.is_none() || self.romaji_buffer.is_empty(),
            "the romaji buffer is empty in the commit display state (revised D-08)"
        );
    }

    /// Commits whatever is currently on screen, right now (D-15)
    ///
    /// In the Selecting state it moves the selected candidate into the commit display
    /// state and then flushes; in the commit display state it flushes as it is. As of
    /// D-181 (Phase 10), the C++ side's reset / input-method-switch path goes through
    /// `finalize_for_reset` instead of this function; `finalize_staged` is now used to
    /// commit the (possibly nested) active step during registration and by a candidate
    /// click (D-116).
    pub fn finalize_staged(&mut self) {
        self.confirm();
        self.flush_last_commit();
    }

    /// During reselection, moves directly to the first candidate of the given kind (D-09)
    ///
    /// Outside the Selecting state, or when there is no candidate of that kind, it does
    /// nothing and returns false (leaving the selection unchanged, like upstream
    /// sekka-select-by-type).
    fn select_first_of(&mut self, kinds: &[CandidateKind]) -> bool {
        if self.state != ConversionState::Selecting {
            return false;
        }
        let index = match self.candidates.iter().position(|c| kinds.contains(&c.kind)) {
            Some(index) => index,
            None => {
                // M012: a kind the hint narrowed away is picked from the body's
                // candidates before narrowing, which become the list.
                let Some(unnarrowed) = self
                    .last_commit
                    .as_ref()
                    .and_then(|l| l.unnarrowed.as_ref())
                else {
                    return false;
                };
                let Some(index) = unnarrowed.iter().position(|c| kinds.contains(&c.kind)) else {
                    return false;
                };
                self.candidates = unnarrowed.clone();
                index
            }
        };
        self.candidate_index = index as i32;
        self.update_preedit_from_candidate();
        true
    }

    /// During reselection, moves directly to the first kanji candidate (with or without okurigana) (Ctrl-A, D-09)
    pub fn select_kanji(&mut self) -> bool {
        self.select_first_of(&[CandidateKind::Kanji, CandidateKind::KanjiWithOkuri])
    }

    /// During reselection, moves directly to the hiragana candidate (Ctrl-U, D-09)
    pub fn select_hiragana(&mut self) -> bool {
        self.select_first_of(&[CandidateKind::Hiragana])
    }

    /// During reselection, moves directly to the katakana candidate (Ctrl-I/Ctrl-K, D-09)
    pub fn select_katakana(&mut self) -> bool {
        self.select_first_of(&[CandidateKind::Katakana])
    }

    /// During reselection, moves directly to the half-width alphabet candidate (Ctrl-L, D-09)
    pub fn select_hankaku(&mut self) -> bool {
        self.select_first_of(&[CandidateKind::AlphabetHankaku])
    }

    /// During reselection, moves directly to the full-width alphabet candidate (Ctrl-E, D-09)
    pub fn select_zenkaku(&mut self) -> bool {
        self.select_first_of(&[CandidateKind::AlphabetZenkaku])
    }

    /// In the commit display state, switches the staged candidate to the first
    /// candidate of the given kind without opening the candidate window (M008:
    /// Ctrl-U hiragana, Ctrl-I/Ctrl-K katakana; Ctrl-L half-width and Ctrl-E
    /// full-width alphabet)
    ///
    /// Only `last_commit`'s `index` and `text` (and the preedit) change: nothing is
    /// committed and nothing is learned here. The switched word is committed later
    /// by the single D-12 flush exactly like any staged candidate, so learning
    /// follows that candidate's own `learn_pair` (generated hiragana/katakana carry
    /// none), the same as picking it in the candidate window. A second Ctrl-J
    /// starts reselection from the switched candidate (`begin_reselect` reads
    /// `last_commit.index`), and BackSpace still reverts to the original romaji
    /// (D-160, `raw_romaji` is untouched). When no candidate of that kind exists,
    /// nothing changes.
    ///
    /// # Returns
    /// true in the commit display state (a staged candidate, outside the
    /// Selecting state), whether or not the staged candidate changed; false
    /// otherwise
    pub fn restage_first_of(&mut self, kinds: &[CandidateKind]) -> bool {
        if self.state != ConversionState::Input {
            return false;
        }
        let Some(last) = self.last_commit.as_mut() else {
            return false;
        };
        let mut found = last.candidates.iter().position(|c| kinds.contains(&c.kind));
        if found.is_none() {
            // M012: a kind the hint narrowed away is picked from the body's
            // candidates before narrowing, which become the staged list.
            if let Some(unnarrowed) = last.unnarrowed.as_ref() {
                found = unnarrowed.iter().position(|c| kinds.contains(&c.kind));
                if found.is_some() {
                    last.candidates = unnarrowed.clone();
                }
            }
        }
        if let Some(index) = found {
            last.index = index;
            last.text = last.candidates[index].display.clone();
            self.preedit = last.text.clone();
        }
        debug_assert!(
            self.romaji_buffer.is_empty(),
            "the romaji buffer is empty in the commit display state (revised D-08)"
        );
        true
    }

    /// Converts and places the first candidate in the preedit (Ctrl-J with a non-empty
    /// romaji buffer, revised D-08)
    ///
    /// Analyses the contents of the romaji buffer, does the work for the conversion mode,
    /// builds the candidate list and then places the first candidate in the preedit. The
    /// commit is deferred until the next key (revised D-08) and no candidate window is
    /// shown. The first candidate and the whole candidate list are cached in
    /// `last_commit`, so a second Ctrl-J from the commit display state can reselect
    /// (D-06).
    fn convert_and_stage(&mut self) -> bool {
        if self.romaji_buffer.is_empty() {
            return false;
        }

        // D-221a (Phase 15): a held `/` with nothing after it has nothing to convert;
        // the key is consumed and nothing changes. Returning false would hand Ctrl-J
        // to the application.
        if self.romaji_buffer == "/" {
            return true;
        }

        // Consult the dictionary in every mode and build the hiragana, katakana and
        // alphabet candidates in upstream's order (D-07).
        let built = self.build_conversion(self.romaji_to_convert());
        self.stage_conversion(built);

        true
    }

    /// The part of the romaji buffer a conversion reads: the buffer without the one
    /// held `/` at its head (D-221, Phase 15), so the candidates, the reading used
    /// for registration and learning never contain it
    fn romaji_to_convert(&self) -> &str {
        self.romaji_buffer
            .strip_prefix('/')
            .unwrap_or(&self.romaji_buffer)
    }

    /// Stages a conversion built from `romaji_to_convert` (the common second half of
    /// Ctrl-J and of the kind keys typed on the romaji, `convert_buffer_to`)
    fn stage_conversion(&mut self, built: BuiltConversion) {
        // M021: converting ends a hint typed after Ctrl-J; Esc on what this
        // stages acts as on any staged candidate.
        self.hint_return = None;

        // D-221 (Phase 15): the held `/` was left out of the candidates; take it off
        // the buffer here so that `stage_built_candidates` can put it back into the
        // raw romaji only.
        let held_slash = self.romaji_buffer.starts_with('/');
        if held_slash {
            self.romaji_buffer.remove(0);
        }

        // Move to the Converting state.
        self.state = ConversionState::Converting;

        // The reading (D-168) is kept only for the non-empty-candidates branch of
        // `stage_built_candidates`; the empty-candidates branch has nothing to
        // register (there is no staged word), so it is dropped there.
        self.candidates = built.candidates;
        self.stage_built_candidates(held_slash, built.reading);
        if let Some(last) = self.last_commit.as_mut() {
            last.unnarrowed = built.unnarrowed;
        }
    }

    /// Converts the romaji being typed straight to the first candidate of the given
    /// kind, as Ctrl-J followed by the kind key would (Ctrl-U/I/K/L/E on the romaji)
    ///
    /// In the Input state with romaji in the buffer, builds the same candidates as
    /// Ctrl-J (`convert_and_stage`) and, when one of them (or, after a hint
    /// narrowed them, one of the body's candidates before narrowing, M012) is of
    /// the given kind, stages the conversion and switches it to that candidate
    /// (`restage_first_of`). The result is exactly the commit display state that
    /// Ctrl-J and then the kind key leave: the next key commits the word, BackSpace
    /// reverts to the romaji (D-160) and Ctrl-J opens the candidate window from it.
    /// With no candidate of that kind, or with only a held `/` in the buffer,
    /// nothing changes and the romaji stays as typed.
    ///
    /// # Returns
    /// true in the Input state with a non-empty romaji buffer (the key is
    /// consumed, whether or not anything changed); false otherwise
    pub fn convert_buffer_to(&mut self, kinds: &[CandidateKind]) -> bool {
        if self.state != ConversionState::Input || self.romaji_buffer.is_empty() {
            return false;
        }
        if self.romaji_buffer == "/" {
            return true;
        }
        let built = self.build_conversion(self.romaji_to_convert());
        let has_kind = built
            .candidates
            .iter()
            .chain(built.unnarrowed.iter().flatten())
            .any(|c| kinds.contains(&c.kind));
        if !has_kind {
            return true;
        }
        self.stage_conversion(built);
        self.restage_first_of(kinds)
    }

    /// Stages the candidate list that `convert_and_stage` just built (its second half)
    ///
    /// Takes the romaji buffer, puts a held `/` back into the raw romaji (D-222) and
    /// then either commits the raw romaji (empty candidate list) or places the first
    /// candidate in the preedit with `last_commit` cached. Split out of
    /// `convert_and_stage` only so that the defensive empty-candidates branch can be
    /// exercised by a unit test; the behaviour is unchanged.
    fn stage_built_candidates(&mut self, held_slash: bool, reading: TypedReading) {
        // Candidate building has finished reading the romaji buffer, so empty it right
        // here (before setting last_commit). That way the invariant "if last_commit is
        // Some then romaji_buffer is empty" (RESEARCH.md Pitfall 2) holds from the moment
        // of the assignment. Clearing the buffer after assigning last_commit instead makes
        // the invariant check right after the assignment report a genuine bug (actually
        // observed during the RED evaluation of this task).
        let mut raw_romaji = std::mem::take(&mut self.romaji_buffer);

        // D-222 (Phase 15): put the held `/` back into `raw_romaji` only, so BackSpace
        // (D-160/D-161, `backspace` unchanged) restores it; the candidates and
        // `reading` above were built without it. This is done before the branch so
        // that the empty-candidates branch below also keeps the `/` (SLASH-05: a held
        // `/` is never silently dropped).
        if held_slash {
            raw_romaji.insert(0, '/');
        }

        if self.candidates.is_empty() {
            // When the candidate list came out empty (a defensive case that D-05 should
            // normally prevent): commit the romaji buffer contents as they are (the held
            // `/` included), with no reselection available.
            self.committed_output = Some(raw_romaji);
            self.last_commit = None;
            self.preedit.clear();
        } else {
            let text = self.candidates[0].display.clone();
            self.preedit = text.clone();
            self.last_commit = Some(LastCommit {
                text,
                candidates: std::mem::take(&mut self.candidates),
                index: 0,
                raw_romaji,
                reading,
                unnarrowed: None,
            });
            debug_assert!(
                self.last_commit.is_none() || self.romaji_buffer.is_empty(),
                "the romaji buffer is empty in the commit display state (revised D-08)"
            );
        }

        self.candidates.clear();
        self.candidate_index = -1;
        self.state = ConversionState::Input;
    }

    /// Enters reselection mode from the commit display state (Ctrl-J with an empty buffer
    /// and a staged candidate, D-06)
    ///
    /// Restores the whole candidate list of the commit display state, moves to the
    /// Selecting state and selects exactly the index that was selected (like upstream
    /// sekka-rK-trans, entering reselection does not automatically advance to the next
    /// candidate). With the deferred commit the word has not been sent to the application
    /// yet, so no delete request is generated at all (stage 1 of D-18).
    fn begin_reselect(&mut self) -> bool {
        let Some(last) = self.last_commit.as_ref() else {
            return false;
        };

        self.candidates = last.candidates.clone();
        self.candidate_index = last.index as i32;
        self.state = ConversionState::Selecting;
        self.update_preedit_from_candidate();

        true
    }

    /// Builds the candidates for one conversion, narrowed by the hint when one
    /// applies (M012, ddskk's skk-hint)
    ///
    /// Ctrl-J and the real-time guide both come here. With no hint key in
    /// effect, no hint key in `romaji`, or a body (the romaji before the first
    /// hint key) that cannot take a hint (`hint::is_hint_body`), the whole of
    /// `romaji` goes to `build_candidate_list_for` unchanged. Otherwise the
    /// body's candidates are built from the body alone (its kana is the
    /// registration reading). The hint (everything after the first hint key, any
    /// case) is looked up by exact headword in every dictionary, and only the
    /// body's candidates that share at least one character with a hint
    /// candidate stay, in their order. When some stay, the alphabet candidates
    /// of the body's list kept for kind switches (`unnarrowed`) spell the whole
    /// of `romaji`. When none stays (no shared character, no such headword, an
    /// empty or half-typed hint) the result is exactly the body's own list,
    /// alphabet candidates spelling the body included, as if only the body had
    /// been typed.
    fn build_conversion(&self, romaji: &str) -> BuiltConversion {
        let split = self
            .hint_key
            .and_then(|key| hint::split_hint(romaji, key))
            .filter(|(body, _)| hint::is_hint_body(body));
        let Some((body, hint_romaji)) = split else {
            let (candidates, reading) = self.build_candidate_list_for(romaji);
            return BuiltConversion {
                candidates,
                reading,
                unnarrowed: None,
            };
        };

        let (body_candidates, reading) = self.build_candidate_list_for(body);
        let mut spelled = body_candidates.clone();
        for c in &mut spelled {
            match c.kind {
                CandidateKind::AlphabetZenkaku => *c = alphabet_zenkaku_candidate(romaji),
                CandidateKind::AlphabetHankaku => *c = alphabet_hankaku_candidate(romaji),
                _ => {}
            }
        }

        let hint_kana = hint::hint_reading(hint_romaji);
        let narrowed = if hint_kana.is_empty() {
            Vec::new()
        } else {
            let chars = hint::hint_chars(&self.lookup_dictionary_exact(&hint_kana));
            hint::narrow(&spelled, &chars)
        };
        if narrowed.is_empty() {
            BuiltConversion {
                candidates: body_candidates,
                reading,
                unnarrowed: None,
            }
        } else {
            BuiltConversion {
                candidates: narrowed,
                reading,
                unnarrowed: Some(spelled),
            }
        }
    }

    /// Branches on the input shape (D-22) and builds the candidate list
    ///
    /// The path is chosen from the result of `classify_input_shape`. `CaseBased` (contains
    /// uppercase, branch 2) and `HiraganaConvertible` (all lowercase, branch 5) run the
    /// existing body unmodified (consult the dictionary in every mode and build the
    /// hiragana, katakana and alphabet candidates in upstream's order, D-07) (D-24).
    /// `Symbol` (anything the romaji table cannot convert, branch 6) is delegated to
    /// `build_symbol_candidates`.
    ///
    /// The second element of the returned tuple is the typed reading for
    /// registration (D-168/D-169, Phase 10): for `CaseBased` /
    /// `HiraganaConvertible` input with no okurigana it is `full_kana` (the
    /// plain kana reading of what the user typed); for okuri-ari input in the
    /// same two branches it also carries the okuri-ari key the word is
    /// recorded under (#5); for every other branch (`NumberOnly` /
    /// `NumberPrefixed` / `Symbol`) it is empty - none of those shapes have a
    /// kana reading a user dictionary entry could be filed under, so
    /// registration on them is refused (D-169).
    ///
    /// The romaji is an explicit argument so that the real-time guide builds the
    /// same list as Ctrl-J for the romaji typed so far without touching the buffer
    /// (D-232), and so that a hint body (M012) is built on its own.
    fn build_candidate_list_for(&self, romaji: &str) -> (Vec<Candidate>, TypedReading) {
        // M005: a buffer containing the prefix/suffix marker is looked up as one
        // whole reading before any shape classification (it would otherwise fall
        // into the symbol branch). Registration is not offered for such a reading
        // (D-169 refuses ASCII readings anyway), so the registration reading is empty.
        if romaji.contains(AFFIX_MARKER) {
            return (self.build_affix_candidates(romaji), TypedReading::default());
        }
        // Symbols alone (`.`, `z.z.`, `c1`): the symbols come first, before any
        // shape classification would sort or fuzzy-match them among other words.
        // No registration reading is offered.
        if let Some(symbols) = symbols_only(romaji) {
            return (
                self.build_symbols_only_candidates(romaji, &symbols),
                TypedReading::default(),
            );
        }
        match classify_input_shape(romaji) {
            InputShape::CaseBased | InputShape::HiraganaConvertible => {
                let request = analyze_input(romaji);
                let (stem_romaji, okuri_romaji) = split_okuri(romaji, request.okuri_position);

                // Converted from the input as typed: a symbol rule is lowercase only.
                let (stem_kana, okuri_kana) =
                    stem_and_okuri_to_kana(romaji, request.okuri_position.unwrap_or(romaji.len()));
                let full_kana = format!("{}{}", stem_kana, okuri_kana);
                let reading = if okuri_romaji.is_empty() {
                    TypedReading::plain(full_kana.clone())
                } else {
                    TypedReading::with_okuri(&stem_kana, &okuri_kana, &okuri_romaji)
                };

                let mut list =
                    self.lookup_dictionary(&stem_romaji, &stem_kana, &okuri_kana, &okuri_romaji);
                list.retain(|c| !has_unfilled_marker(c));
                self.append_number_candidates(romaji, &mut list);
                list.push(hiragana_candidate(&full_kana));
                list.push(katakana_candidate(&full_kana));
                list.push(alphabet_zenkaku_candidate(romaji));
                list.push(alphabet_hankaku_candidate(romaji));

                sort_candidates(&mut list, request.mode);
                (list, reading)
            }
            InputShape::NumberOnly => (
                self.build_number_candidates(romaji),
                TypedReading::default(),
            ),
            InputShape::NumberPrefixed => (
                self.build_number_prefixed_candidates(romaji),
                TypedReading::default(),
            ),
            InputShape::Symbol => (
                self.build_symbol_candidates(romaji),
                TypedReading::default(),
            ),
        }
    }

    /// Candidate building for branch 3 (digits only) (D-21, upstream
    /// `emacs/sekka-henkan.el:273-279`)
    ///
    /// No dictionary is consulted at all. As upstream, there are exactly 4 candidates, in
    /// the order `#1` (full-width) -> the bare half-width digits -> `#2` (per-digit kanji
    /// numerals) -> `#3` (positional kanji numerals). All four get `CandidateKind::Kanji`
    /// (the same treatment as the existing `classify_dictionary_kind`, which classifies a
    /// word containing neither kanji nor hiragana as `Kanji`). No kana or katakana
    /// candidate is built and `sort_candidates` is not called (D-23/D-24). Full-width and
    /// half-width alphabet candidates are **not** added either - only upstream's branch 3
    /// does not call for alphabet candidates, asymmetrically with branches 4 and 6
    /// (RESEARCH.md Pitfall 6).
    fn build_number_candidates(&self, digits: &str) -> Vec<Candidate> {
        vec![
            Candidate {
                display: sharp_number("#1", digits),
                reading: digits.to_string(),
                kind: CandidateKind::Kanji,
                score: 1.0,
                last_selected: 0,
                // D-32: no dictionary was consulted at all, so nothing is learned (stays None).
                tier: 0,
                learn_pair: None,
            },
            Candidate {
                display: digits.to_string(),
                reading: digits.to_string(),
                kind: CandidateKind::Kanji,
                score: 1.0,
                last_selected: 0,
                tier: 0,
                learn_pair: None,
            },
            Candidate {
                display: sharp_number("#2", digits),
                reading: digits.to_string(),
                kind: CandidateKind::Kanji,
                score: 1.0,
                last_selected: 0,
                tier: 0,
                learn_pair: None,
            },
            Candidate {
                display: sharp_number("#3", digits),
                reading: digits.to_string(),
                kind: CandidateKind::Kanji,
                score: 1.0,
                last_selected: 0,
                tier: 0,
                learn_pair: None,
            },
        ]
    }

    /// Candidate building for branch 4 (digit-leading, `#`-substituted dictionary lookup)
    /// (D-21, upstream `emacs/sekka-henkan.el:147-183`)
    ///
    /// Builds `replaced` (with the digit parts replaced by `#`) and the extracted digit
    /// runs `num_runs` via `replace_digit_runs_with_hash`. `replaced` goes through the
    /// existing `romaji_to_kana` to become a reading (`#` is not in the romaji table, so
    /// the pass-through rule of `try_convert` leaves it as it is). The reading is passed
    /// straight to the existing `lookup_dictionary` (as okuri-nashi, with empty
    /// `okuri_kana` and `okuri_romaji`). Calling `lookup_dictionary` rather than the
    /// exact-match-only `lookup_dictionary_exact` is where the correction of D-23 is
    /// implemented - upstream `sekka-henkan--okuri-nashi-and-number` passes the
    /// `#`-substituted string to `sekka-henkan--okuri-nashi`, and that function does
    /// Jaro-Winkler fuzzy search in addition to exact matching. The `display` of each
    /// candidate obtained goes through `substitute_sharp_markers` and candidates that come
    /// back `None` (a mismatch between the number of `#` markers and the number of digit
    /// runs) are dropped. Finally the full-width and half-width alphabet candidates (D-05)
    /// are appended in that order (branch 4 does call for alphabet candidates upstream;
    /// note the asymmetry with branch 3, RESEARCH.md Pitfall 6). No kana or katakana
    /// candidate is built and the candidates are not reordered (D-23/D-24).
    fn build_number_prefixed_candidates(&self, raw_input: &str) -> Vec<Candidate> {
        let mut list = self.lookup_numbers(raw_input);
        list.push(alphabet_zenkaku_candidate(raw_input));
        list.push(alphabet_hankaku_candidate(raw_input));
        list
    }

    /// Looks up `romaji` with every digit run replaced by `#` and puts the digits back
    /// into the words found
    ///
    /// The case of `romaji` is ignored. A word whose number of markers differs from the
    /// number of digit runs is dropped. Words that read the same once the digits are in
    /// (`#0` and `#8` below 1000, `#2` and `#3` for one digit) become one candidate.
    fn lookup_numbers(&self, romaji: &str) -> Vec<Candidate> {
        let (replaced, num_runs) = replace_digit_runs_with_hash(&romaji.to_ascii_lowercase());
        let reading = romaji_to_kana(&replaced);

        let mut list: Vec<Candidate> = Vec::new();
        let mut seen: HashMap<String, usize> = HashMap::new();
        for cand in self.lookup_dictionary(&replaced, &reading, "", "") {
            if let Some(display) = substitute_sharp_markers(&cand.display, &num_runs) {
                merge_candidate(&mut list, &mut seen, Candidate { display, ..cand });
            }
        }
        list
    }

    /// Adds the number words of input containing uppercase and digits (`Dai3kai` -> 第３回,
    /// `2023Nen` -> ２０２３年) to the candidates found for the input as typed
    ///
    /// The digits may stand anywhere in the input. The words found for the input as typed
    /// come before the number words of the same match stage. Upstream sekka converts
    /// numbers only in all-lowercase input that starts with a digit.
    fn append_number_candidates(&self, romaji: &str, list: &mut Vec<Candidate>) {
        let has_digit = romaji.contains(|c: char| c.is_ascii_digit());
        let has_uppercase = romaji.contains(|c: char| c.is_ascii_uppercase());
        if !has_digit || !has_uppercase {
            return;
        }
        let mut seen: HashMap<String, usize> = list
            .iter()
            .enumerate()
            .map(|(i, c)| (c.display.clone(), i))
            .collect();
        for cand in self.lookup_numbers(romaji) {
            // An abbreviation reading (`h#` -> 平成#0年) is taken only as an exact match, so
            // that `H2O` does not become a year.
            if match_stage(cand.tier) == 0 || !cand.reading.is_ascii() {
                merge_candidate(list, &mut seen, cand);
            }
        }
    }

    /// Candidate building for input containing the prefix/suffix marker `>` (M005)
    ///
    /// The whole buffer (kana plus `>`) is one reading: `chou>` -> `ちょう>`, `>teki`
    /// -> `>てき`, `>` -> `>`, `chou>kousoku` -> `ちょう>こうそく`. `romaji_to_kana`
    /// passes the `>` through unchanged, and an `n` right before it becomes `ん`
    /// exactly as before any other symbol (`kan>` -> `かん>`). Only exact matches
    /// from every dictionary (master and user) are taken; no SymSpell and no
    /// Jaro-Winkler search is run on a marked reading (M9). The D-05 generated
    /// candidates (hiragana, katakana, full-width and half-width romaji as typed) are
    /// always appended, so a reading the dictionaries do not have still converts like
    /// any unknown word. The list is sorted with the kanji-first group order, so a
    /// dictionary word (超, 的) is the first candidate even for lowercase input, and
    /// the last-selected order of learning applies within the dictionary group.
    /// Learning goes through the dictionary key (`learn_pair`), i.e. the marked
    /// reading.
    fn build_affix_candidates(&self, romaji: &str) -> Vec<Candidate> {
        let reading = romaji_to_kana(&romaji.to_ascii_lowercase());
        let mut list = self.lookup_dictionary_exact(&reading);
        list.retain(|c| !has_unfilled_marker(c));
        list.push(hiragana_candidate(&reading));
        list.push(katakana_candidate(&reading));
        list.push(alphabet_zenkaku_candidate(romaji));
        list.push(alphabet_hankaku_candidate(romaji));
        sort_candidates(&mut list, ConversionMode::KanjiConvert);
        list
    }

    /// Candidate building for branch 6 (symbols and anything else) (D-23/D-25)
    ///
    /// Places only the exact-match results from `lookup_dictionary_exact` at the front, in
    /// the order the dictionary stores them (D-25; the candidates are not reordered.
    /// Calling `sort_candidates` would sink the dictionary-derived candidates to the end
    /// via `group_rank` and break the "leave it to learning" design of D-25). No hiragana
    /// or katakana candidate is built and no fuzzy search is done (D-23; upstream
    /// `sekka-henkan--non-kanji`, `emacs/sekka-henkan.el:286-293`, is exact-match only).
    /// The full-width and half-width alphabet candidates (D-05) are appended at the end.
    fn build_symbol_candidates(&self, romaji: &str) -> Vec<Candidate> {
        let reading = romaji_to_kana(romaji);
        let mut list = self.lookup_dictionary_exact(&reading);
        list.retain(|c| !has_unfilled_marker(c));
        list.push(alphabet_zenkaku_candidate(romaji));
        list.push(alphabet_hankaku_candidate(romaji));
        list
    }

    /// Candidate building for input made of symbol rules only (romaji.rs
    /// `SYMBOL_RULES`, such as `.` -> `。`, `z.z.` -> `……` or `c1` -> `①`)
    ///
    /// The symbols are kana, so they come first as the hiragana candidate (Ctrl-U
    /// finds it), then the exact-match dictionary entries for them as a reading
    /// (`「` has 『 and others, `。` has none; an entry equal to the symbols is
    /// dropped), then the full-width and half-width alphabet candidates. There is
    /// no fuzzy search, as words with a similar reading mean nothing here. The
    /// list is not sorted, so learning never moves the symbols from the head.
    fn build_symbols_only_candidates(&self, romaji: &str, symbols: &str) -> Vec<Candidate> {
        let mut list = vec![hiragana_candidate(symbols)];
        list.extend(
            self.lookup_dictionary_exact(symbols)
                .into_iter()
                .filter(|c| c.display != symbols && !has_unfilled_marker(c)),
        );
        list.push(alphabet_zenkaku_candidate(romaji));
        list.push(alphabet_hankaku_candidate(romaji));
        list
    }

    /// Performs exact-match dictionary lookup only (no fuzzy search)
    ///
    /// A helper carved out of the exact-match part of `lookup_dictionary`. It is called
    /// both from `lookup_dictionary` for branches 2 and 5 (which then continue with fuzzy
    /// search) and from `build_symbol_candidates` for branch 6 (which stops at exact
    /// matching, D-23). Appending okurigana is the caller's job (`lookup_dictionary`
    /// appends `okuri_kana` to the results, but the symbol branch has no notion of
    /// okurigana, so it is not done here). Carving this out must not change the candidate
    /// lists of branches 2 and 5 (the golden test of Task 1 detects that).
    fn lookup_dictionary_exact(&self, exact_key: &str) -> Vec<Candidate> {
        let mut candidates: Vec<Candidate> = Vec::new();
        let mut seen: HashMap<String, usize> = HashMap::new();

        let hidden = self.hidden_words(exact_key);
        for dict in &self.dictionaries {
            let entries = visible_entries(dict.as_ref(), exact_key, &hidden);
            if !entries.is_empty() {
                for c in build_candidates(exact_key, &entries, 1.0, 0) {
                    merge_candidate(&mut candidates, &mut seen, c);
                }
            }
        }

        candidates
    }

    /// The words every dictionary hid under `key` (#9), which candidate
    /// building leaves out wherever they come from
    fn hidden_words(&self, key: &str) -> Vec<String> {
        self.dictionaries
            .iter()
            .flat_map(|dict| dict.hidden_words(key).unwrap_or_default())
            .collect()
    }

    /// Performs dictionary lookup and fuzzy search with the stem romaji query and the stem
    /// kana (appending okurigana when there is any) (D-57/D-59/D-74)
    ///
    /// Even in all-lowercase mode the dictionary is consulted okuri-nashi (D-07: "the
    /// result of an okuri-nashi search with the lowercase reading").
    ///
    /// **Exact-match part (unchanged):** for okuri-ari conversion (a non-empty
    /// `okuri_romaji`), the exact-match key is built to follow the okuri-ari convention of
    /// SKK-JISYO.L (stem_kana plus the first character of the okurigana romaji; see
    /// `okuri_key_suffix`). In SKK-JISYO.L, かん (okuri-nashi noun, headed by 缶) and かんj
    /// (okuri-ari, 感 only) are separate entries, and failing to distinguish them lets an
    /// unrelated noun candidate steal the first slot at score=1.0 in okurigana mode
    /// (G-01.1-6b).
    ///
    /// **Fuzzy search part (rebuilt in D-57/D-59/D-74):** okuri-ari conversion (a non-empty
    /// `okuri_romaji`) stops at exact matching here (D-74; going further would mean defining
    /// our own canonicalization rules for okuri-ari keys in romaji space, which is out of
    /// scope). Okuri-nashi conversion uses the lowercased `stem_romaji` as the query
    /// (matching `raw-roman = (sekka-downcase keyword)` in upstream
    /// `sekka-henkan--okuri-nashi`; the index side is lowercase canonical Hepburn, so
    /// forgetting to lowercase means `Nihongo` never hits anything), cuts an adaptive prefix
    /// with `roman_index::query_prefix` and reads the `roman_bucket` of each dictionary
    /// exactly once (no full dictionary scan per Ctrl-J, D-59). Keys already handled by
    /// exact matching are removed from the collected buckets, and the rest go through
    /// `fuzzy::fuzzy_filter_roman` (threshold 0.94, with the length-difference cutoff) to
    /// become candidates.
    ///
    /// Dictionary-derived candidates are deduplicated per display string with
    /// `merge_candidate` (G-01.1-6a: the same spelling gets generated several times both
    /// because okuri-ari verbs have one key per conjugating consonant and because the same
    /// word exists in several dictionaries).
    ///
    /// Order: exact matches (tier 0, score 1.0) are pushed first, then SymSpell (tier 1),
    /// then the JW<1.0 fuzzy matches (tier 2). This matches upstream's four-stage structure
    /// "exact match -> JW=1.0 -> SymSpell -> JW<1.0" (lifting the Deferred of D-58,
    /// 03.1-01). `sort_candidates` places the exact-match stage (tier 0) ahead of the
    /// fuzzy stage (tier 1/2), then orders within a stage by the last-selected sequence
    /// number (descending, D-191) and then by tier (D-144/D-146). The push order here only
    /// matters for candidates that end up next to each other after that sort, and for
    /// `learn_pair`'s first-wins (D-32/D-33). `merge_candidate` does not depend on this
    /// push order for how it folds last_selected and tier (D-147).
    ///
    /// **SymSpell part (tier 1, 03.1-01/03.1-02, all four paths):** it walks all four paths
    /// of upstream `sekka-symspell-search` (lines 181-238): path 2 (a delete variant of
    /// `stem_kana` is itself a dictionary key; distance fixed at 1, no recomputation), path
    /// 3 (`stem_kana` itself hits the index, i.e. the dictionary key is one character
    /// longer) and path 4 (a delete variant of `stem_kana` hits the index, i.e. a
    /// substitution). For index hits (paths 3 and 4) the distance is recomputed with
    /// `strsim::levenshtein` and only `0 < dist <= 1` is accepted (false positives from
    /// hash collisions are dropped here; distance 0 is already handled by exact matching,
    /// matching the `(> dist 0)` of upstream `sekka-henkan--okuri-nashi`). Across all four
    /// paths, deduplication is first-wins over **a single set of kana keys** (matching
    /// upstream's single `seen` hash), and only after every path has finished are they
    /// sorted once, following upstream `sekka-jisyo-approximate-search` (lines 403-434)
    /// (ascending distance -> okuri-ari keys last -> ascending length difference from the
    /// query -> ascending kana key, the last stage being a deterministic tie-break in the
    /// style of fuzzy.rs), before becoming candidates (so the same key is never looked up
    /// twice from several paths, which is what makes the absence of a cap in D-97
    /// workable). The user dictionary index (D-95) is the responsibility of the
    /// `Dictionary::symspell_bucket` implementation (`UserDict`); no distinction is made
    /// here by caller.
    fn lookup_dictionary(
        &self,
        stem_romaji: &str,
        stem_kana: &str,
        okuri_kana: &str,
        okuri_romaji: &str,
    ) -> Vec<Candidate> {
        let mut all_candidates: Vec<Candidate> = Vec::new();
        let mut seen: HashMap<String, usize> = HashMap::new();

        let suffix = okuri_key_suffix(okuri_romaji);
        let exact_key = match suffix {
            Some(c) => format!("{}{}", stem_kana, c),
            None => stem_kana.to_string(),
        };

        // Dictionary lookup (exact match) - unchanged.
        let mut exact_candidates = self.lookup_dictionary_exact(&exact_key);
        // Append the okurigana to the display string when there is any.
        if !okuri_kana.is_empty() {
            for c in &mut exact_candidates {
                c.display = format!("{}{}", c.display, okuri_kana);
            }
        }
        for c in exact_candidates {
            merge_candidate(&mut all_candidates, &mut seen, c);
        }

        // D-74: okuri-ari conversion does no fuzzy search at all and stops at exact matching.
        if !okuri_romaji.is_empty() {
            return all_candidates;
        }

        // tier 1: SymSpell (03.1-02, all four paths). Deduplicated first-wins over a
        // single set of kana keys (symspell_seen); sorted and turned into candidates once,
        // only after every path has finished (so the same key is never looked up twice
        // from several paths).
        let mut symspell_hits: Vec<(String, usize)> = Vec::new(); // (kana key, distance)
        let mut symspell_seen: HashMap<String, ()> = HashMap::new();

        // Path 2: a delete variant of stem_kana is itself a dictionary key (distance fixed
        // at 1; upstream does not recompute here, since a single deletion makes distance 1 obvious).
        for variant in symspell::delete_variants(stem_kana) {
            if variant == exact_key
                || symspell_seen.contains_key(&variant)
                || is_affix_key(&variant)
            {
                continue;
            }
            for dict in &self.dictionaries {
                if let Ok(entries) = dict.lookup(&variant) {
                    if !entries.is_empty() {
                        symspell_seen.insert(variant.clone(), ());
                        symspell_hits.push((variant.clone(), 1));
                        break;
                    }
                }
            }
        }

        // Path 3: stem_kana itself hits the index as "somebody's delete variant"
        // (the case where the dictionary key is one character longer than stem_kana).
        for dict in &self.dictionaries {
            for key in dict.symspell_bucket(stem_kana).unwrap_or_default() {
                // M005: prefix/suffix keys (`あの>`, `>てき`) are never fuzzy hits of an
                // ordinary reading (here, `あの` would reach `あの>` at distance 1).
                if key == exact_key || symspell_seen.contains_key(&key) || is_affix_key(&key) {
                    continue;
                }
                // False positives from hash collisions are dropped here (D-92). Distance 0
                // is already handled by exact matching (matching the (> dist 0) of upstream
                // sekka-henkan--okuri-nashi).
                let dist = strsim::levenshtein(stem_kana, &key);
                if dist == 0 || dist > 1 {
                    continue;
                }
                symspell_seen.insert(key.clone(), ());
                symspell_hits.push((key, dist));
            }
        }

        // Path 4: a delete variant of stem_kana hits the index (the substitution case;
        // deleting one character from each leaves them sharing the same delete variant).
        for variant in symspell::delete_variants(stem_kana) {
            for dict in &self.dictionaries {
                for key in dict.symspell_bucket(&variant).unwrap_or_default() {
                    if key == exact_key || symspell_seen.contains_key(&key) || is_affix_key(&key) {
                        continue;
                    }
                    let dist = strsim::levenshtein(stem_kana, &key);
                    if dist == 0 || dist > 1 {
                        continue;
                    }
                    symspell_seen.insert(key.clone(), ());
                    symspell_hits.push((key, dist));
                }
            }
        }

        // tier-1 key order. This departs from upstream sekka: upstream
        // (`sekka-jisyo-approximate-search` lines 403-434 plus the length difference of
        // `sekka-symspell-search` lines 222-233) sorts by distance -> okuri-ari last ->
        // length difference, which always puts a same-length substitution key ahead of a key
        // that adds one kana to the reading, burying the intended word when the user dropped
        // the last kana of the reading. Two stages are inserted before the length difference
        // so that such trailing-omission keys come first. The full order (all ascending):
        // 1. distance;
        // 2. okuri-ari keys last. Kept ahead of the romaji stages because an okuri-ari key
        //    such as `かんj` normalizes to `kanj` and would look deceptively close in romaji
        //    (no `query-is-kana` branch is needed: stem_kana here is always kana);
        // 3. trailing-extension keys first: the key starts with stem_kana and is exactly
        //    one character longer;
        // 4. Levenshtein distance between the Hepburn romaji of stem_kana and of the key
        //    (both normalized with `kana_to_hepburn`, not the raw typed romaji), so an added
        //    kana with a shorter romaji comes earlier;
        // 5. length difference from stem_kana, in characters;
        // 6. kana key, as the final deterministic tie-break (absent upstream; it matches the
        //    "ties by ascending kana key" style fuzzy.rs already uses).
        // The order is per key, so candidates within one key keep their dictionary order.
        // Because keys are now looked up in this order, when the same display comes from
        // several distance-1 keys, both its position and the reading recorded in the user
        // dictionary on commit (first-wins in `merge_candidate` and `learn_pair`) follow the
        // key that comes first under this order.
        // Romaji is computed once for stem_kana and once per key (cached sort key), and
        // non-kana characters (`#`, ASCII) pass through `kana_to_hepburn` unchanged.
        let stem_kana_len = stem_kana.chars().count();
        let stem_hepburn = kana_to_hepburn(stem_kana);
        symspell_hits.sort_by_cached_key(|(key, dist)| {
            let key_len = key.chars().count();
            let is_extension = key_len == stem_kana_len + 1 && key.starts_with(stem_kana);
            (
                *dist,
                roman_index::ends_with_ascii_alpha(key),
                !is_extension,
                strsim::levenshtein(&stem_hepburn, &kana_to_hepburn(key)),
                key_len.abs_diff(stem_kana_len),
                key.clone(),
            )
        });

        // D-97: no cap on the count. Every key after the sort becomes a candidate.
        for (key, _dist) in &symspell_hits {
            let hidden = self.hidden_words(key);
            for dict in &self.dictionaries {
                let entries = visible_entries(dict.as_ref(), key, &hidden);
                if !entries.is_empty() {
                    for c in build_candidates(key, &entries, SYMSPELL_TIER_SCORE, 1) {
                        merge_candidate(&mut all_candidates, &mut seen, c);
                    }
                }
            }
        }

        // D-57/D-59: fuzzy search between romaji strings. The query is the raw romaji
        // lowercased (the raw-roman of upstream sekka-henkan--okuri-nashi).
        let query = stem_romaji.to_lowercase();
        let Some(prefix) = roman_index::query_prefix(&query) else {
            return all_candidates;
        };

        let mut bucket: Vec<RomanKey> = Vec::new();
        for dict in &self.dictionaries {
            if let Ok(results) = dict.roman_bucket(&prefix) {
                for rk in results {
                    // Exclude keys already handled by exact matching, and (M005) the
                    // prefix readings the romaji index holds (`ちょう>` as `chou>`).
                    if rk.reading != exact_key && !is_affix_key(&rk.reading) {
                        bucket.push(rk);
                    }
                }
            }
        }

        let fuzzy_matches = fuzzy_filter_roman(&query, &bucket, &FuzzySearchConfig::default());

        // okuri_kana is necessarily empty here (we only reach this point when okuri_romaji is empty, D-74).
        for fm in &fuzzy_matches {
            let hidden = self.hidden_words(&fm.key);
            for dict in &self.dictionaries {
                let entries = visible_entries(dict.as_ref(), &fm.key, &hidden);
                if !entries.is_empty() {
                    let candidates = build_candidates(&fm.key, &entries, fm.score, 2);
                    for c in candidates {
                        merge_candidate(&mut all_candidates, &mut seen, c);
                    }
                }
            }
        }

        all_candidates
    }

    /// Updates the preedit with the currently selected candidate
    fn update_preedit_from_candidate(&mut self) {
        if self.candidate_index >= 0 && (self.candidate_index as usize) < self.candidates.len() {
            self.preedit = self.candidates[self.candidate_index as usize]
                .display
                .clone();
        }
    }
}

#[cfg(test)]
#[allow(non_snake_case)] // so that test names can contain state names (Input and so on)
mod tests {
    use super::*;
    use crate::dictionary::dict_format;
    use crate::dictionary::immutable_dict::ImmutableFileDict;
    use crate::dictionary::user_dict::UserDict;
    use crate::dictionary::{DictEntry, DictError, Dictionary, DictionaryMode, RomanKey};
    use crate::kana_romaji::kana_to_hepburn;
    use crate::roman_index::MIN_INDEX_ROMAN_LEN;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    /// Mock dictionary for tests
    ///
    /// A test-only dictionary that keeps a reading -> entries mapping in memory.
    struct MockDictionary {
        entries: Vec<(String, Vec<DictEntry>)>,
        path: PathBuf,
        /// How many times `save()` was called (for the delegation test of `save_dictionaries`).
        save_calls: AtomicUsize,
        /// When `true`, `save()` returns an error (for the error propagation test of `save_dictionaries`).
        save_should_fail: bool,
    }

    impl MockDictionary {
        /// Creates an empty mock dictionary
        fn new() -> Self {
            MockDictionary {
                entries: Vec::new(),
                path: PathBuf::from("/tmp/mock_dict"),
                save_calls: AtomicUsize::new(0),
                save_should_fail: false,
            }
        }

        /// Makes the mock return a failure every time `save()` is called
        fn with_save_failure(mut self) -> Self {
            self.save_should_fail = true;
            self
        }

        /// Returns how many times `save()` was called
        fn save_call_count(&self) -> usize {
            self.save_calls.load(Ordering::SeqCst)
        }

        /// Adds a reading/entry pair
        fn add_entry(&mut self, reading: &str, word: &str) {
            if let Some((_, entries)) = self.entries.iter_mut().find(|(k, _)| k == reading) {
                entries.push(DictEntry::new(word));
            } else {
                self.entries
                    .push((reading.to_string(), vec![DictEntry::new(word)]));
            }
        }

        /// Adds a reading/entry pair with a last-selected number
        fn add_entry_with_last_selected(&mut self, reading: &str, word: &str, last_selected: u64) {
            if let Some((_, entries)) = self.entries.iter_mut().find(|(k, _)| k == reading) {
                entries.push(DictEntry::new(word).with_last_selected(last_selected));
            } else {
                self.entries.push((
                    reading.to_string(),
                    vec![DictEntry::new(word).with_last_selected(last_selected)],
                ));
            }
        }
    }

    impl Dictionary for MockDictionary {
        fn lookup(&self, reading: &str) -> Result<Vec<DictEntry>, DictError> {
            Ok(self
                .entries
                .iter()
                .find(|(k, _)| k == reading)
                .map(|(_, v)| v.clone())
                .unwrap_or_default())
        }

        fn prefix_search(&self, prefix: &str) -> Result<Vec<(String, Vec<DictEntry>)>, DictError> {
            Ok(self
                .entries
                .iter()
                .filter(|(k, _)| k.starts_with(prefix))
                .cloned()
                .collect())
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn mode(&self) -> DictionaryMode {
            DictionaryMode::ReadOnly
        }

        /// Records how many times `save()` was called (for tests).
        /// Always returns an error when `save_should_fail` is `true`.
        fn save(&self) -> Result<(), DictError> {
            self.save_calls.fetch_add(1, Ordering::SeqCst);
            if self.save_should_fail {
                Err(DictError::SerializationError(
                    "mock save failure".to_string(),
                ))
            } else {
                Ok(())
            }
        }

        /// Reads a romaji index bucket (for tests).
        ///
        /// The exclusion rules are kept identical to `is_roman_index_eligible` in
        /// `dictionary::dict_format::write_dict` (02.1-01): (a) the canonical romaji length
        /// is at least `MIN_INDEX_ROMAN_LEN`, and (b) the last character of the kana key is
        /// not an ASCII letter (excluding the okuri-ari conventional keys of SKK-JISYO.L,
        /// `かんj` / `おこなu`). If these two conditions drift apart, the context tests would
        /// pin behaviour that differs from the real dictionary.
        fn roman_bucket(&self, roman_prefix: &str) -> Result<Vec<RomanKey>, DictError> {
            let mut result = Vec::new();
            for (reading, _) in &self.entries {
                let roman = kana_to_hepburn(reading);
                let roman_len_ok = roman.chars().count() >= MIN_INDEX_ROMAN_LEN;
                let last_char_is_ascii_alpha = reading
                    .chars()
                    .next_back()
                    .map(|c| c.is_ascii_alphabetic())
                    .unwrap_or(false);
                if roman_len_ok && !last_char_is_ascii_alpha && roman.starts_with(roman_prefix) {
                    result.push(RomanKey {
                        reading: reading.clone(),
                        roman,
                    });
                }
            }
            Ok(result)
        }
    }

    /// Feeds romaji input, presses Ctrl-J (staging it in the preedit) and Ctrl-J again
    /// (reselection), then returns the string of the first candidate placed in the preedit.
    /// The caller can assert further on the return value and the state (revised D-08:
    /// Ctrl-J only stages into the preedit without committing, so this also confirms the
    /// precondition that poll_output stays None).
    fn commit_then_reselect(ctx: &mut SekkaContext, input: &str) -> String {
        for ch in input.chars() {
            ctx.process_key(ch, false);
        }
        let staged = ctx.process_key('\0', true);
        assert!(
            staged,
            "Ctrl-J should place the first candidate in the preedit"
        );
        assert!(
            ctx.poll_output().is_none(),
            "with the deferred commit, poll_output should be None right after Ctrl-J"
        );
        let committed = ctx.get_preedit().to_string();
        let entered = ctx.process_key('\0', true);
        assert!(
            entered,
            "a second Ctrl-J in the commit display state should enter reselection"
        );
        committed
    }

    // === Symbol rules (z rules from SKK, c1 to c0 from SKKFEP) ===

    /// Every candidate's display string in the reselection after converting `input`
    fn symbol_rule_candidates(ctx: &mut SekkaContext, input: &str) -> Vec<String> {
        commit_then_reselect(ctx, input);
        ctx.get_candidates()
            .iter()
            .map(|c| c.display.clone())
            .collect()
    }

    #[test]
    fn every_symbol_rule_alone_converts_to_its_symbol_first() {
        for (input, symbol) in crate::romaji::SYMBOL_RULES {
            let mut ctx = SekkaContext::new();
            let mut dict = MockDictionary::new();
            // A word whose reading is the hiragana of the input with the symbol
            // passed through, and one under the symbol itself.
            dict.add_entry(symbol, "SYMBOL-WORD");
            dict.add_entry(symbol, symbol);
            ctx.add_dictionary(Arc::new(dict));

            let staged = commit_then_reselect(&mut ctx, input);
            assert_eq!(staged, symbol, "input={:?}", input);
            let displays: Vec<String> = ctx
                .get_candidates()
                .iter()
                .map(|c| c.display.clone())
                .collect();
            assert_eq!(
                displays,
                [
                    symbol.to_string(),
                    "SYMBOL-WORD".to_string(),
                    alphabet_zenkaku_candidate(input).display,
                    input.to_string(),
                ],
                "input={:?}: the symbol, the dictionary entry (no duplicate), the alphabet",
                input
            );
        }
    }

    #[test]
    fn the_next_key_commits_the_symbol() {
        for (input, symbol) in [
            ("z.", "…"),
            ("zk", "↑"),
            ("z,", "・"),
            (".", "。"),
            ("c1", "①"),
            ("c0", "⑩"),
        ] {
            let mut ctx = SekkaContext::new();
            for ch in input.chars() {
                ctx.process_key(ch, false);
            }
            assert!(ctx.process_key('\0', true));
            assert_eq!(ctx.get_preedit(), symbol, "input={:?}", input);
            ctx.process_key('a', false);
            assert_eq!(
                ctx.poll_output().as_deref(),
                Some(symbol),
                "input={:?}",
                input
            );
            assert_eq!(ctx.get_preedit(), "a");
        }
    }

    #[test]
    fn a_learned_dictionary_entry_never_moves_the_symbol_from_the_head() {
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry_with_last_selected("…", "LEARNED", 99);
        // A word a fuzzy search on the romaji could find stays out of the list.
        dict.add_entry("ずー", "ZOO");
        ctx.add_dictionary(Arc::new(dict));
        assert_eq!(
            symbol_rule_candidates(&mut ctx, "z."),
            ["…", "LEARNED", "ｚ．", "z."]
        );
    }

    #[test]
    fn symbols_convert_with_the_kana_around_them() {
        for (input, expected) in [
            ("desu.", ["です。", "デス。", "ｄｅｓｕ．", "desu."]),
            ("[ka]", ["「か」", "「カ」", "［ｋａ］", "[ka]"]),
        ] {
            let mut ctx = SekkaContext::new();
            assert_eq!(symbol_rule_candidates(&mut ctx, input), expected);
        }
        let mut ctx = SekkaContext::new();
        assert_eq!(
            symbol_rule_candidates(&mut ctx, "z.z."),
            ["……", "ｚ．ｚ．", "z.z."]
        );
    }

    #[test]
    fn a_symbol_after_okurigana_follows_the_word() {
        let mut dict = MockDictionary::new();
        dict.add_entry("かk", "書");
        let dict = Arc::new(dict);
        for (input, expected) in [
            ("KaKu.", "書く。"),
            ("kaKu.", "書く。"),
            ("KaKuz.", "書く…"),
            ("KaKu)", "書く)"),
            ("KaKuz)", "書く）"),
        ] {
            let mut ctx = SekkaContext::new();
            ctx.add_dictionary(dict.clone());
            assert_eq!(commit_then_reselect(&mut ctx, input), expected, "{}", input);
        }
    }

    #[test]
    fn an_uppercase_letter_never_starts_a_symbol_rule() {
        for input in ["Z.", "C1", "KaZ."] {
            let mut ctx = SekkaContext::new();
            let displays = symbol_rule_candidates(&mut ctx, input);
            assert!(
                !displays.iter().any(|d| d.contains(['…', '①'])),
                "{:?}: {:?}",
                input,
                displays
            );
        }
    }

    #[test]
    fn a_symbol_stays_as_typed_when_the_rest_does_not_convert() {
        for (input, expected) in [(".NET", ".ねt"), ("OK!", "おk!")] {
            let mut ctx = SekkaContext::new();
            assert_eq!(commit_then_reselect(&mut ctx, input), expected);
        }
    }

    #[test]
    fn an_abbreviation_with_a_period_is_still_found() {
        let mut dict = MockDictionary::new();
        dict.add_entry("mr.", "ミスター");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));
        assert_eq!(commit_then_reselect(&mut ctx, "Mr."), "ミスター");
    }

    #[test]
    fn a_rule_typed_after_converting_another_word_is_a_whole_input() {
        // `kore` Ctrl-J, then `z.`: the `z` commits これ and starts a new input,
        // so the second Ctrl-J sees just `z.`.
        let mut ctx = SekkaContext::new();
        for ch in "kore".chars() {
            ctx.process_key(ch, false);
        }
        assert!(ctx.process_key('\0', true));
        assert_eq!(ctx.get_preedit(), "これ");
        for ch in "z.".chars() {
            ctx.process_key(ch, false);
        }
        assert_eq!(ctx.poll_output().as_deref(), Some("これ"));
        assert!(ctx.process_key('\0', true));
        assert_eq!(ctx.get_preedit(), "…");
    }

    #[test]
    fn excluded_keys_do_not_convert_to_symbols() {
        // z; (the default hint key) and zL (an uppercase letter decides the
        // conversion type) are not symbol rules.
        let mut ctx = SekkaContext::new();
        ctx.set_hint_key(Some(';'));
        let displays = symbol_rule_candidates(&mut ctx, "z;");
        assert!(!displays.iter().any(|d| d.contains('゛')), "{:?}", displays);
        assert_eq!(displays[0], "ｚ；");

        let mut ctx = SekkaContext::new();
        let displays = symbol_rule_candidates(&mut ctx, "zL");
        assert!(!displays.iter().any(|d| d.contains('⇒')), "{:?}", displays);
    }

    #[test]
    fn a_held_slash_before_a_symbol_rule_is_dropped_as_usual() {
        // The slash separator (D-221) drops the held `/` before converting, so
        // what is converted is just `z.`, a whole input.
        let mut ctx = SekkaContext::new();
        for ch in "ka".chars() {
            ctx.process_key(ch, false);
        }
        assert!(ctx.commit_and_hold_slash());
        assert_eq!(ctx.poll_output().as_deref(), Some("ka"));
        for ch in "z.".chars() {
            ctx.process_key(ch, false);
        }
        assert!(ctx.process_key('\0', true));
        assert_eq!(ctx.get_preedit(), "…");
    }

    #[test]
    fn a_symbol_is_buffered_unless_it_is_the_hint_or_the_sticky_key() {
        let mut ctx = SekkaContext::new();
        assert!(ctx.buffers_symbol('('));
        ctx.set_hint_key(Some('('));
        assert!(!ctx.buffers_symbol('('));
        assert!(ctx.buffers_symbol(')'));
        ctx.set_hint_key(None);
        ctx.set_sticky_key(Some('*'));
        assert!(!ctx.buffers_symbol('*'));
        assert!(ctx.buffers_symbol('('));
    }

    // === State transition tests ===

    #[test]
    fn the_initial_state_is_input() {
        let ctx = SekkaContext::new();
        assert_eq!(ctx.state(), ConversionState::Input);
        assert_eq!(ctx.get_candidate_index(), -1);
        assert!(ctx.get_candidates().is_empty());
        assert_eq!(ctx.get_preedit(), "");
    }

    #[test]
    fn ctrl_j_stages_the_first_candidate_without_committing() {
        let mut ctx = SekkaContext::new();
        // Romaji input.
        ctx.process_key('k', false);
        ctx.process_key('a', false);
        assert_eq!(ctx.state(), ConversionState::Input);

        // Ctrl-J places the first candidate in the preedit (no candidate window and no
        // committed_output either; revised D-08).
        let consumed = ctx.process_key('\0', true);
        assert!(consumed);
        assert_eq!(ctx.state(), ConversionState::Input);
        assert!(ctx.get_candidates().is_empty());
        assert_eq!(ctx.get_candidate_index(), -1);
        assert_eq!(ctx.get_preedit(), "か");

        let output = ctx.poll_output();
        assert!(output.is_none());
    }

    #[test]
    fn confirming_moves_from_selecting_to_input() {
        let mut ctx = SekkaContext::new();
        commit_then_reselect(&mut ctx, "ka");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        ctx.confirm();
        assert_eq!(ctx.state(), ConversionState::Input);
    }

    #[test]
    fn cancelling_moves_from_selecting_to_input() {
        let mut ctx = SekkaContext::new();
        let committed = commit_then_reselect(&mut ctx, "ka");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        ctx.cancel();
        assert_eq!(ctx.state(), ConversionState::Input);
        // Cancelling does not commit; it only puts the original first candidate back in the preedit (revised D-08).
        assert_eq!(ctx.get_preedit(), committed);
        assert!(ctx.poll_output().is_none());
    }

    #[test]
    fn the_full_state_transition_cycle() {
        // Input -> (staged in the preedit) -> Input -> reselection (Selecting) -> confirm -> Input
        let mut ctx = SekkaContext::new();
        assert_eq!(ctx.state(), ConversionState::Input);

        ctx.process_key('a', false);
        ctx.process_key('\0', true);
        assert_eq!(ctx.state(), ConversionState::Input);
        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.get_preedit(), "あ");

        ctx.process_key('\0', true);
        assert_eq!(ctx.state(), ConversionState::Selecting);

        ctx.confirm();
        assert_eq!(ctx.state(), ConversionState::Input);
        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.get_preedit(), "あ");
    }

    // === Romaji buffer and preedit tests ===

    #[test]
    fn romaji_input_updates_the_preedit() {
        let mut ctx = SekkaContext::new();
        ctx.process_key('k', false);
        assert_eq!(ctx.get_preedit(), "k");

        ctx.process_key('a', false);
        assert_eq!(ctx.get_preedit(), "ka");

        ctx.process_key('n', false);
        assert_eq!(ctx.get_preedit(), "kan");

        ctx.process_key('j', false);
        assert_eq!(ctx.get_preedit(), "kanj");

        ctx.process_key('i', false);
        assert_eq!(ctx.get_preedit(), "kanji");
    }

    #[test]
    fn reset_clears_all_state() {
        let mut ctx = SekkaContext::new();
        ctx.process_key('k', false);
        ctx.process_key('a', false);
        ctx.process_key('\0', true);

        ctx.reset();
        assert_eq!(ctx.state(), ConversionState::Input);
        assert_eq!(ctx.get_preedit(), "");
        assert!(ctx.get_candidates().is_empty());
        assert_eq!(ctx.get_candidate_index(), -1);
        assert!(ctx.poll_output().is_none());
    }

    // === Real-time guide tests (GUIDE-01 / D-232 / D-233, Phase 16) ===

    /// A top-level context whose dictionary knows the words the guide tests use.
    /// Every guide test builds its contexts through here so that two contexts fed
    /// the same input see the same dictionary (D-232 equivalence checks).
    fn guide_test_context() -> SekkaContext {
        let mut dict = MockDictionary::new();
        dict.add_entry("にほんご", "日本語");
        dict.add_entry("えいご", "英語");
        dict.add_entry("かんじ", "漢字");
        dict.add_entry("かんj", "感");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));
        ctx
    }

    /// Types every character of `text` as ordinary key input.
    fn guide_type(ctx: &mut SekkaContext, text: &str) {
        for ch in text.chars() {
            ctx.process_key(ch, false);
        }
    }

    #[test]
    fn guide_is_off_until_the_first_trigger() {
        // GUIDE-02: nothing is shown before the first trigger key, however much is
        // typed.
        let mut ctx = guide_test_context();
        guide_type(&mut ctx, "Nihongo");
        assert_eq!(ctx.guide_text_at(Instant::now()), None);
        assert_eq!(ctx.guide_remaining_at(Instant::now()), None);
    }

    #[test]
    fn guide_shows_the_ctrl_j_first_candidate_in_brackets() {
        // GUIDE-01 / D-232: the guide is the first candidate Ctrl-J would stage,
        // wrapped in brackets - an uppercase head gives the dictionary word, an
        // all-lowercase input gives the hiragana.
        let t0 = Instant::now();
        let mut ctx = guide_test_context();
        ctx.extend_guide_at(t0);
        guide_type(&mut ctx, "Nihongo");
        assert_eq!(
            ctx.guide_text_at(t0 + Duration::from_secs(1)),
            Some("[日本語]".to_string())
        );

        let mut lower = guide_test_context();
        lower.extend_guide_at(t0);
        guide_type(&mut lower, "nihongo");
        assert_eq!(
            lower.guide_text_at(t0 + Duration::from_secs(1)),
            Some("[にほんご]".to_string())
        );
    }

    #[test]
    fn guide_window_shows_at_29_999_seconds_and_not_at_30_000() {
        // GUIDE-02 / D-233: the window closes exactly 30 seconds after the trigger;
        // the deadline itself is already outside it. The clock is injected, so no
        // test sleeps.
        let t0 = Instant::now();
        let mut ctx = guide_test_context();
        ctx.extend_guide_at(t0);
        guide_type(&mut ctx, "Nihongo");

        assert_eq!(
            ctx.guide_text_at(t0 + Duration::from_millis(29_999)),
            Some("[日本語]".to_string())
        );
        assert_eq!(ctx.guide_text_at(t0 + Duration::from_millis(30_000)), None);
        assert_eq!(ctx.guide_text_at(t0 + Duration::from_millis(30_001)), None);
        assert_eq!(
            ctx.guide_remaining_at(t0 + Duration::from_millis(29_999)),
            Some(Duration::from_millis(1))
        );
        assert_eq!(
            ctx.guide_remaining_at(t0 + Duration::from_millis(30_000)),
            None
        );
    }

    #[test]
    fn guide_window_is_extended_by_a_later_trigger() {
        // D-230 (the time side): a later trigger moves the deadline to 30 seconds
        // after itself.
        let t0 = Instant::now();
        let mut ctx = guide_test_context();
        ctx.extend_guide_at(t0);
        guide_type(&mut ctx, "Nihongo");
        ctx.extend_guide_at(t0 + Duration::from_secs(20));

        assert_eq!(
            ctx.guide_text_at(t0 + Duration::from_millis(49_999)),
            Some("[日本語]".to_string())
        );
        assert_eq!(ctx.guide_text_at(t0 + Duration::from_millis(50_000)), None);
    }

    #[test]
    fn guide_is_hidden_in_the_commit_display_and_during_reselection() {
        // D-232: nothing is shown while Ctrl-J's first candidate is on screen (commit
        // display) or while choosing again among candidates; the window itself stays
        // open, so the guide is back as soon as new romaji is typed.
        let t0 = Instant::now();
        let at = t0 + Duration::from_secs(1);
        let mut ctx = guide_test_context();
        ctx.extend_guide_at(t0);
        guide_type(&mut ctx, "Nihongo");
        assert!(ctx.guide_text_at(at).is_some());

        assert!(ctx.process_key('\0', true));
        assert_eq!(ctx.guide_text_at(at), None, "commit display");

        assert!(ctx.process_key('\0', true));
        assert_eq!(ctx.state(), ConversionState::Selecting);
        assert_eq!(ctx.guide_text_at(at), None, "reselecting");

        ctx.cancel();
        assert_eq!(ctx.guide_text_at(at), None, "commit display after cancel");

        ctx.process_key('E', false);
        assert!(ctx.guide_text_at(at).is_some(), "window is still open");
    }

    #[test]
    fn guide_is_hidden_while_registering_at_every_step() {
        // D-232: nothing is shown while registering a word - neither on the outer
        // context nor on a nested registration step. The inner contexts the keys are
        // routed to never own a window (only the outermost context does), so for them
        // the test pins "no window" itself; asking an inner context for its guide text
        // would return `None` even without the registration guard.
        let t0 = Instant::now();
        let at = t0 + Duration::from_secs(1);
        let mut ctx = guide_test_context();
        ctx.extend_guide_at(t0);
        guide_type(&mut ctx, "Nihongo");
        assert!(ctx.process_key('\0', true));
        assert!(ctx.begin_registration());

        guide_type(ctx.active_mut(), "Eigo");
        assert_eq!(ctx.guide_text_at(at), None, "outer step");
        assert_eq!(
            ctx.active().guide_remaining_at(at),
            None,
            "inner step has no window"
        );

        assert!(ctx.active_mut().process_key('\0', true));
        assert!(ctx.active_mut().begin_registration());
        guide_type(ctx.active_mut(), "Kanji");
        assert_eq!(ctx.guide_text_at(at), None, "outer step, nested");
        assert_eq!(
            ctx.active().guide_remaining_at(at),
            None,
            "innermost step has no window"
        );
    }

    #[test]
    fn empty_candidates_branch_keeps_the_held_slash_in_committed_output() {
        // ac0d4a6 / D-222 / SLASH-05: when the candidate list comes out empty (the
        // defensive branch D-05 normally prevents), the held `/` that
        // `convert_and_stage` dropped before building candidates is put back and
        // committed together with the raw romaji; nothing is staged.
        let mut ctx = SekkaContext::new();
        ctx.romaji_buffer = "kanji".to_string();
        ctx.state = ConversionState::Converting;
        ctx.candidates.clear();
        ctx.stage_built_candidates(true, TypedReading::default());

        assert_eq!(ctx.poll_output(), Some("/kanji".to_string()));
        assert!(ctx.last_commit.is_none(), "no reselection is available");
        assert_eq!(ctx.preedit, "");
        assert!(ctx.romaji_buffer.is_empty());
        assert_eq!(ctx.candidate_index, -1);
        assert_eq!(ctx.state, ConversionState::Input);
    }

    #[test]
    fn guide_uses_only_the_romaji_after_a_held_slash() {
        // D-232 / D-221: a held `/` at the head of the buffer is dropped exactly once,
        // like Ctrl-J does; a lone `/` has nothing to show.
        let t0 = Instant::now();
        let at = t0 + Duration::from_secs(1);
        let mut ctx = guide_test_context();
        ctx.extend_guide_at(t0);
        guide_type(&mut ctx, "Linux");
        assert!(ctx.commit_and_hold_slash());
        assert_eq!(ctx.guide_text_at(at), None, "a lone held slash");
        guide_type(&mut ctx, "Nihongo");
        assert_eq!(ctx.guide_text_at(at), Some("[日本語]".to_string()));
        assert_eq!(ctx.poll_output(), Some("Linux".to_string()));

        // A chain of slashes: the first is committed, a new one is held, so only a
        // lone `/` is left again.
        let mut chained = guide_test_context();
        chained.extend_guide_at(t0);
        chained.process_key('Z', false);
        assert!(chained.commit_and_hold_slash());
        assert!(chained.commit_and_hold_slash());
        assert_eq!(
            chained.guide_text_at(at),
            None,
            "a held slash after a chain"
        );

        // Nothing typed at all.
        let mut empty = guide_test_context();
        empty.extend_guide_at(t0);
        assert_eq!(empty.guide_text_at(at), None, "empty buffer");
    }

    #[test]
    fn guide_matches_the_ctrl_j_first_candidate_for_every_input_shape() {
        // D-232 (RESEARCH Pattern 2, measured): for every input shape the guide is
        // exactly what Ctrl-J would put in the preedit, in brackets.
        let t0 = Instant::now();
        let at = t0 + Duration::from_secs(1);
        let inputs = [
            "Nihongo", "nihongo", "Kanji", "kaNji", "and", "123", "1ji", ".", "yuwe", "Kanj",
            "nihogno", "c", "-", "?!",
        ];
        for input in inputs {
            let mut guided = guide_test_context();
            guided.extend_guide_at(t0);
            guide_type(&mut guided, input);
            let guide = guided.guide_text_at(at);

            let mut converted = guide_test_context();
            guide_type(&mut converted, input);
            assert!(
                converted.process_key('\0', true),
                "Ctrl-J did not stage {input:?}"
            );
            let expected = format!("[{}]", converted.get_preedit());

            assert_eq!(
                guide,
                Some(expected),
                "guide differs from Ctrl-J for {input:?}"
            );
        }
    }

    #[test]
    fn guide_leaves_the_buffer_and_the_next_conversion_unchanged() {
        // D-232 (non-destructive): computing the guide must not touch the buffer, the
        // state or any output, and the Ctrl-J after it must give the same result as
        // Ctrl-J with no guide in between.
        let t0 = Instant::now();
        let at = t0 + Duration::from_secs(1);
        let mut ctx = guide_test_context();
        ctx.extend_guide_at(t0);
        guide_type(&mut ctx, "Kanji");
        let before = ctx.get_preedit().to_string();

        assert!(ctx.guide_text_at(at).is_some());
        assert!(ctx.guide_text_at(at).is_some());
        assert_eq!(ctx.get_preedit(), before);
        assert_eq!(ctx.state(), ConversionState::Input);
        assert_eq!(ctx.poll_output(), None);

        assert!(ctx.process_key('\0', true));
        let mut plain = guide_test_context();
        guide_type(&mut plain, "Kanji");
        assert!(plain.process_key('\0', true));
        assert_eq!(ctx.get_preedit(), plain.get_preedit());
    }

    #[test]
    fn guide_stop_closes_the_window_until_the_next_trigger() {
        // D-231: Ctrl-G stops the guide; it stays off until the next trigger key.
        let t0 = Instant::now();
        let mut ctx = guide_test_context();
        ctx.extend_guide_at(t0);
        guide_type(&mut ctx, "Nihongo");
        ctx.stop_guide();
        assert_eq!(ctx.guide_text_at(t0 + Duration::from_secs(1)), None);
        assert_eq!(ctx.guide_remaining_at(t0 + Duration::from_secs(1)), None);

        ctx.extend_guide_at(t0 + Duration::from_secs(2));
        assert_eq!(
            ctx.guide_text_at(t0 + Duration::from_secs(3)),
            Some("[日本語]".to_string())
        );
    }

    #[test]
    fn guide_window_is_closed_by_reset() {
        // D-231 / D-14 / D-15: a focus change, an input method switch or an explicit
        // reset closes the window; typing afterwards shows nothing.
        let t0 = Instant::now();
        let mut ctx = guide_test_context();
        ctx.extend_guide_at(t0);
        guide_type(&mut ctx, "Nihongo");
        ctx.reset();
        assert_eq!(ctx.guide_remaining_at(t0 + Duration::from_secs(1)), None);
        guide_type(&mut ctx, "Eigo");
        assert_eq!(ctx.guide_text_at(t0 + Duration::from_secs(1)), None);
    }

    // === Always-on real-time guide tests ===

    /// Types `text` as ordinary key input, noting each key at `at`, as the C ABI
    /// does.
    fn live_type(ctx: &mut SekkaContext, text: &str, at: Instant) {
        for ch in text.chars() {
            ctx.note_key_at(at);
            ctx.process_key(ch, false);
        }
    }

    #[test]
    fn live_guide_needs_no_trigger() {
        // There is no window: the guide is shown from the first key, before any
        // Ctrl-J, and long after the last one.
        let t0 = Instant::now();
        let mut ctx = guide_test_context();
        live_type(&mut ctx, "Nihongo", t0);
        assert_eq!(ctx.live_guide_at(t0), Some("[日本語]".to_string()));
        assert_eq!(
            ctx.live_guide_at(t0 + Duration::from_secs(3600)),
            Some("[日本語]".to_string())
        );

        let mut lower = guide_test_context();
        live_type(&mut lower, "nihongo", t0);
        assert_eq!(lower.live_guide_at(t0), Some("[にほんご]".to_string()));
    }

    #[test]
    fn live_guide_keeps_the_last_guide_while_a_consonant_waits() {
        // `nihongoh`: the "h" waits for its vowel, so until the settle time the
        // guide is that of `nihongo`; then it is what Ctrl-J gives for
        // `nihongoh` as it is, which is only the letters in full width, so nothing.
        let t0 = Instant::now();
        let mut ctx = guide_test_context();
        live_type(&mut ctx, "nihongoh", t0);
        let just_before = t0 + GUIDE_SETTLE - Duration::from_millis(1);
        assert_eq!(
            ctx.live_guide_at(just_before),
            Some("[にほんご]".to_string())
        );
        assert_eq!(ctx.live_guide_at(t0 + GUIDE_SETTLE), None);
        assert_eq!(ctx.settled_guide(), None);
    }

    #[test]
    fn live_guide_shows_the_settled_result_after_the_settle_time() {
        // `kanJ` (`kanJi` being typed): the "J" waits for its vowel, so while
        // typing on the guide is that of `kan`; once the typing stops it is what
        // Ctrl-J gives for `kanJ` as it is: the stem with the typed okurigana.
        let t0 = Instant::now();
        let mut ctx = guide_test_context();
        live_type(&mut ctx, "kanJ", t0);
        assert_eq!(
            ctx.live_guide_at(t0 + Duration::from_millis(100)),
            Some("[かん]".to_string())
        );
        assert_eq!(ctx.settled_guide(), Some("[感j]".to_string()));
        assert_eq!(
            ctx.live_guide_at(t0 + GUIDE_SETTLE),
            Some("[感j]".to_string())
        );
    }

    #[test]
    fn live_guide_shows_nothing_when_only_a_consonant_is_typed() {
        // `ky` waits for its vowel and nothing before it is complete, so nothing
        // is shown until the typing stops.
        let t0 = Instant::now();
        let mut ctx = guide_test_context();
        live_type(&mut ctx, "ky", t0);
        assert_eq!(ctx.live_guide_at(t0), None);
    }

    #[test]
    fn live_guide_hides_letters_in_another_width() {
        // `the` can no longer be romaji, and Ctrl-J would only widen the letters.
        let t0 = Instant::now();
        let mut ctx = guide_test_context();
        live_type(&mut ctx, "the", t0);
        assert_eq!(ctx.live_guide_at(t0), None);
        assert_eq!(ctx.live_guide_change_at(t0), None);
    }

    #[test]
    fn live_guide_change_is_counted_from_the_last_key() {
        let t0 = Instant::now();
        let mut ctx = guide_test_context();
        live_type(&mut ctx, "nihongo", t0);
        // Complete romaji: nothing changes without a key.
        assert_eq!(ctx.live_guide_change_at(t0), None);
        let t1 = t0 + Duration::from_millis(50);
        live_type(&mut ctx, "h", t1);
        assert_eq!(
            ctx.live_guide_change_at(t1 + Duration::from_millis(100)),
            Some(GUIDE_SETTLE - Duration::from_millis(100))
        );
        assert_eq!(ctx.live_guide_change_at(t1 + GUIDE_SETTLE), None);
    }

    #[test]
    fn live_guide_is_hidden_in_the_commit_display_and_after_a_reset() {
        let t0 = Instant::now();
        let mut ctx = guide_test_context();
        live_type(&mut ctx, "Nihongo", t0);
        ctx.process_key('\0', true);
        assert_eq!(ctx.live_guide_at(t0), None);
        assert_eq!(ctx.settled_guide(), None);

        let mut reset = guide_test_context();
        live_type(&mut reset, "Nihongo", t0);
        reset.reset();
        assert_eq!(reset.live_guide_at(t0), None);
    }

    // === Empty input handling tests ===

    #[test]
    fn empty_input_does_not_convert() {
        let mut ctx = SekkaContext::new();
        let consumed = ctx.process_key('\0', true);
        assert!(!consumed);
        assert_eq!(ctx.state(), ConversionState::Input);
    }

    // === Hiragana-only mode conversion tests ===

    #[test]
    fn all_lowercase_input_stages_hiragana_as_the_first_candidate() {
        let mut ctx = SekkaContext::new();
        for ch in "kanji".chars() {
            ctx.process_key(ch, false);
        }
        let consumed = ctx.process_key('\0', true);
        assert!(consumed);
        assert_eq!(ctx.state(), ConversionState::Input);

        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.get_preedit(), "かんじ");
    }

    // === Uppercase pattern conversion tests ===

    #[test]
    fn an_uppercase_head_gives_kanji_conversion_mode() {
        // "Kanji" -> KanjiConvert mode
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("かんじ", "漢字");
        dict.add_entry("かんじ", "感じ");
        ctx.add_dictionary(Arc::new(dict));

        commit_then_reselect(&mut ctx, "Kanji");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        // Check the candidate list of the Selecting state entered through reselection.
        let candidates = ctx.get_candidates();
        // Dictionary candidates + hiragana + katakana
        assert!(candidates.len() >= 3);
        // The dictionary candidates are present.
        assert!(candidates.iter().any(|c| c.display == "漢字"));
        assert!(candidates.iter().any(|c| c.display == "感じ"));
        // The fallback candidates are present.
        assert!(candidates.iter().any(|c| c.display == "かんじ"));
        assert!(candidates.iter().any(|c| c.display == "カンジ"));
    }

    #[test]
    fn lowercase_head_with_uppercase_inside_gives_conversion_with_okurigana() {
        // "kanJi" -> KanjiWithOkuri mode
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("かんj", "感");
        dict.add_entry("かん", "缶");
        ctx.add_dictionary(Arc::new(dict));

        commit_then_reselect(&mut ctx, "kanJi");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        let candidates = ctx.get_candidates();
        // The candidate derived from the okuri-ari key (かんj) is shown with its okurigana.
        assert!(candidates.iter().any(|c| c.display == "感じ"));
        // No candidate derived from the unrelated okuri-nashi reading key (かん) creeps in (G-01.1-6b).
        assert!(!candidates.iter().any(|c| c.display == "缶じ"));
    }

    #[test]
    fn uppercase_head_and_tail_gives_the_okurigana_marker() {
        // "OkonaU" -> OkuriMarker mode
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("おこなu", "行");
        ctx.add_dictionary(Arc::new(dict));

        commit_then_reselect(&mut ctx, "OkonaU");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        let candidates = ctx.get_candidates();
        // The dictionary candidate is shown with its okurigana.
        assert!(candidates.iter().any(|c| c.display == "行う"));
    }

    #[test]
    fn kanji_conversion_mode_without_a_dictionary_yields_only_fallback_candidates() {
        // "Kanji", but the dictionary is empty.
        let mut ctx = SekkaContext::new();
        commit_then_reselect(&mut ctx, "Kanji");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        let candidates = ctx.get_candidates();
        // Only the hiragana and katakana fallback candidates.
        assert!(candidates.len() >= 2);
        assert!(candidates.iter().any(|c| c.display == "かんじ"));
        assert!(candidates.iter().any(|c| c.display == "カンジ"));
    }

    // === Candidate selection tests ===

    #[test]
    fn next_and_previous_candidate_change_the_selection() {
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("かんじ", "漢字");
        dict.add_entry("かんじ", "感じ");
        ctx.add_dictionary(Arc::new(dict));

        commit_then_reselect(&mut ctx, "Kanji");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        // The initial selection of reselection is the candidate just committed (the first one).
        assert_eq!(ctx.get_candidate_index(), 0);

        // Next candidate.
        ctx.next_candidate();
        assert_eq!(ctx.get_candidate_index(), 1);

        // Previous candidate.
        ctx.prev_candidate();
        assert_eq!(ctx.get_candidate_index(), 0);
    }

    #[test]
    fn candidate_selection_wraps_around() {
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("か", "蚊");
        ctx.add_dictionary(Arc::new(dict));

        commit_then_reselect(&mut ctx, "Ka");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        let count = ctx.get_candidates().len() as i32;
        // Advance to the end.
        for _ in 0..count - 1 {
            ctx.next_candidate();
        }
        assert_eq!(ctx.get_candidate_index(), count - 1);

        // One more wraps back to the start.
        ctx.next_candidate();
        assert_eq!(ctx.get_candidate_index(), 0);

        // Going back from the start moves to the end.
        ctx.prev_candidate();
        assert_eq!(ctx.get_candidate_index(), count - 1);
    }

    // === Commit and output tests ===

    #[test]
    fn confirming_stages_the_candidate_in_the_preedit_without_committing() {
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry_with_last_selected("かんじ", "漢字", 10);
        ctx.add_dictionary(Arc::new(dict));

        commit_then_reselect(&mut ctx, "Kanji");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        // Move the candidate selected during reselection into the commit display state (revised D-08; nothing is sent to the application yet).
        ctx.confirm();

        assert!(ctx.poll_output().is_none());
        assert!(!ctx.get_preedit().is_empty());
    }

    #[test]
    fn it_is_staged_in_the_preedit_in_hiragana_only_mode() {
        let mut ctx = SekkaContext::new();
        for ch in "kanji".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);

        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.get_preedit(), "かんじ");
    }

    // === Input refusal tests for the Selecting state ===

    #[test]
    fn character_input_is_refused_in_the_selecting_state() {
        let mut ctx = SekkaContext::new();
        commit_then_reselect(&mut ctx, "a");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        // Character input is not processed in the Selecting state.
        let consumed = ctx.process_key('b', false);
        assert!(!consumed);
    }

    // === Repeated conversion cycle tests ===

    #[test]
    fn input_and_conversion_work_again_after_a_commit() {
        let mut ctx = SekkaContext::new();

        // First cycle: only staged in the preedit, not committed.
        ctx.process_key('a', false);
        ctx.process_key('\0', true);
        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.get_preedit(), "あ");

        // The next character input flushes it and new romaji input begins (D-12).
        ctx.process_key('i', false);
        let out1 = ctx.poll_output();
        assert_eq!(out1, Some("あ".to_string()));
        assert_eq!(ctx.get_preedit(), "i");

        // Second cycle.
        ctx.process_key('\0', true);
        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.get_preedit(), "い");
    }

    #[test]
    fn conversion_works_again_after_cancelling() {
        let mut ctx = SekkaContext::new();
        commit_then_reselect(&mut ctx, "ka");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        ctx.cancel();
        assert_eq!(ctx.state(), ConversionState::Input);

        // After cancelling, typing something new flushes the word that cancelling had put
        // back into the preedit (D-12) and conversion proceeds as usual.
        ctx.process_key('i', false);
        assert!(ctx.poll_output().is_some());

        let consumed = ctx.process_key('\0', true);
        assert!(consumed);
        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.get_preedit(), "い");
    }

    // === Preedit update tests ===

    #[test]
    fn selecting_a_candidate_updates_the_preedit() {
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("か", "蚊");
        dict.add_entry("か", "火");
        ctx.add_dictionary(Arc::new(dict));

        commit_then_reselect(&mut ctx, "Ka");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        // The initial preedit is the first candidate.
        let initial_preedit = ctx.get_preedit().to_string();
        assert!(!initial_preedit.is_empty());

        // The next candidate changes the preedit.
        ctx.next_candidate();
        let next_preedit = ctx.get_preedit().to_string();
        // With several candidates the preedit should change
        // (what ends up first depends on the dictionary, through the sort order).
        assert!(!next_preedit.is_empty());
    }

    // === Immediate commit, reselection and cancel tests (D-04/D-06/D-08) ===

    #[test]
    fn a_second_ctrl_j_right_after_a_commit_enters_reselection_mode() {
        let mut ctx = SekkaContext::new();
        ctx.process_key('K', false);
        ctx.process_key('a', false);
        let consumed = ctx.process_key('\0', true);
        assert!(consumed);
        assert!(ctx.poll_output().is_none());

        let entered = ctx.process_key('\0', true);
        assert!(entered);
        assert_eq!(ctx.state(), ConversionState::Selecting);
        assert_eq!(ctx.get_candidate_index(), 0);
        assert_eq!(ctx.get_preedit(), "か");
        // Entering reselection causes no commit at all (stage 1 of D-18).
        assert!(ctx.poll_output().is_none());
    }

    #[test]
    fn a_multi_character_committed_word_is_not_committed_when_entering_reselection() {
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("かんじ", "漢字");
        ctx.add_dictionary(Arc::new(dict));

        for ch in "Kanji".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.get_preedit(), "漢字");

        let entered = ctx.process_key('\0', true);
        assert!(entered);
        assert_eq!(ctx.state(), ConversionState::Selecting);
        // Even for a multi-character committed word such as 「漢字」, entering reselection causes no commit.
        assert!(ctx.poll_output().is_none());
    }

    #[test]
    fn ctrl_j_during_reselection_advances_to_the_next_page() {
        // M013: Ctrl-J moves to the head of the next page; with three candidates
        // per page the four candidates of Ka make two pages.
        let mut ctx = SekkaContext::new();
        ctx.set_selection_keys("asd");
        commit_then_reselect(&mut ctx, "Ka");
        assert_eq!(ctx.state(), ConversionState::Selecting);
        assert_eq!(ctx.get_candidate_index(), 0);

        let consumed = ctx.process_key('\0', true);
        assert!(consumed);
        assert_eq!(ctx.state(), ConversionState::Selecting);
        assert_eq!(ctx.get_candidate_index(), 3);

        ctx.process_key('\0', true);
        assert_eq!(ctx.get_candidate_index(), 0);
    }

    #[test]
    fn cancelling_returns_to_the_preedit_of_the_originally_committed_word() {
        let mut ctx = SekkaContext::new();
        let committed = commit_then_reselect(&mut ctx, "Ka");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        // Even after advancing to the next candidate, cancelling returns to the originally committed word.
        ctx.next_candidate();
        ctx.cancel();
        assert_eq!(ctx.state(), ConversionState::Input);
        assert_eq!(ctx.get_preedit(), committed);
        assert!(ctx.poll_output().is_none());

        // A Ctrl-J right after cancelling can reselect again.
        let entered = ctx.process_key('\0', true);
        assert!(entered);
        assert_eq!(ctx.state(), ConversionState::Selecting);
    }

    #[test]
    fn confirming_updates_the_last_commit_to_the_selected_candidate() {
        let mut ctx = SekkaContext::new();
        commit_then_reselect(&mut ctx, "Ka");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        ctx.next_candidate();
        ctx.confirm();
        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.get_preedit(), "カ");

        let entered = ctx.process_key('\0', true);
        assert!(entered);
        assert_eq!(ctx.state(), ConversionState::Selecting);
        assert_eq!(ctx.get_candidate_index(), 1);
        assert!(ctx.poll_output().is_none());
    }

    #[test]
    fn character_input_invalidates_the_last_commit() {
        let mut ctx = SekkaContext::new();
        ctx.process_key('a', false);
        ctx.process_key('\0', true);
        ctx.poll_output();
        assert!(ctx.last_commit.is_some());

        ctx.process_key('i', false);
        assert!(ctx.last_commit.is_none());
    }

    #[test]
    fn reset_invalidates_the_last_commit() {
        let mut ctx = SekkaContext::new();
        ctx.process_key('a', false);
        ctx.process_key('\0', true);
        ctx.poll_output();
        assert!(ctx.last_commit.is_some());

        ctx.reset();
        // The romaji buffer is empty too, so a Ctrl-J with an invalidated last commit is not consumed.
        let consumed = ctx.process_key('\0', true);
        assert!(!consumed);
    }

    // === Candidate composition and order (D-07/D-05) ===

    #[test]
    fn all_lowercase_input_starts_with_hiragana_and_ends_with_kanji() {
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("かんじ", "漢字");
        ctx.add_dictionary(Arc::new(dict));

        let committed = commit_then_reselect(&mut ctx, "kanji");
        assert_eq!(committed, "かんじ");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(
            displays,
            vec!["かんじ", "カンジ", "ｋａｎｊｉ", "kanji", "漢字"]
        );
    }

    #[test]
    fn with_uppercase_the_candidates_start_with_kanji_and_end_with_the_alphabet() {
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("かんじ", "漢字");
        dict.add_entry("かんじ", "感じ");
        ctx.add_dictionary(Arc::new(dict));

        let committed = commit_then_reselect(&mut ctx, "Kanji");
        assert_eq!(committed, "漢字");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(
            displays,
            vec!["漢字", "感じ", "かんじ", "カンジ", "Ｋａｎｊｉ", "Kanji"]
        );
    }

    #[test]
    fn the_alphabet_candidate_for_inner_uppercase_keeps_the_typed_case() {
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("かんj", "感");
        ctx.add_dictionary(Arc::new(dict));

        let committed = commit_then_reselect(&mut ctx, "kanJi");
        assert_eq!(committed, "感じ");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(
            displays,
            vec!["感じ", "かんじ", "カンジ", "ｋａｎＪｉ", "kanJi"]
        );
    }

    #[test]
    fn the_candidate_composition_of_the_okurigana_marker() {
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("おこなu", "行");
        ctx.add_dictionary(Arc::new(dict));

        let committed = commit_then_reselect(&mut ctx, "OkonaU");
        assert_eq!(committed, "行う");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(displays[0], "行う");
        let len = displays.len();
        assert_eq!(&displays[len - 2..], ["ＯｋｏｎａＵ", "OkonaU"]);
    }

    // === D-57/D-59: regression for fuzzy search between romaji strings (measured in the ROADMAP Background) ===

    /// RED target (02.1-02 Task 2): a regression test that the typo `Nihogno` reaches the
    /// `日本語` entry of `にほんご`. It prevents a recurrence of what the ROADMAP Background
    /// measured: "the typo Nihogno -> 二歩 (no way back to the intended 日本語)".
    ///
    /// Until `MockDictionary` overrides `Dictionary::roman_bucket`, the default
    /// implementation (returning nothing) applies, the fuzzy search path silently verifies
    /// nothing and this test fails (exactly as the key_links warning of 02.1-01 says).
    #[test]
    fn the_typo_nihogno_reaches_nihongo() {
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("にほんご", "日本語");
        ctx.add_dictionary(Arc::new(dict));

        commit_then_reselect(&mut ctx, "Nihogno");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert!(
            displays.contains(&"日本語"),
            "the candidate list for the typo Nihogno should contain 日本語: {:?}",
            displays
        );
    }

    // === Regression tests for a real SKK-JISYO.L setup (G-01.1-6a / G-01.1-6b) ===

    /// Mock dictionary reproducing the real data layout of SKK-JISYO.L
    ///
    /// Okuri-ari verbs have a separate key per conjugating consonant and are separate
    /// entries from the okuri-nashi reading key. Built by inspecting the real SKK-JISYO.L
    /// directly (.planning/debug/g-01.1-6a-candidate-dedup.md,
    /// .planning/debug/g-01.1-6b-kanji-ranking.md).
    fn realistic_mock_dictionary() -> MockDictionary {
        let mut dict = MockDictionary::new();
        // 「行う」 has 8 keys (one per conjugating consonant). Only w/u/i also carry 「行な」.
        dict.add_entry("おこなw", "行");
        dict.add_entry("おこなw", "行な");
        dict.add_entry("おこなu", "行");
        dict.add_entry("おこなu", "行な");
        dict.add_entry("おこなi", "行");
        dict.add_entry("おこなi", "行な");
        dict.add_entry("おこなt", "行");
        dict.add_entry("おこなo", "行");
        dict.add_entry("おこなh", "行");
        dict.add_entry("おこなe", "行");
        dict.add_entry("おこなc", "行");
        // 「おこない」 is the okuri-nashi reading key (a separate entry).
        dict.add_entry("おこない", "行い");
        dict.add_entry("おこない", "行ない");
        // The okuri-ari key 「かんj」 (感 only) and the unrelated okuri-nashi noun key
        // 「かん」 (headed by 缶; this reproduces かん /缶/勘;山勘/間/感/観/.../ from the real
        // SKK-JISYO.L, including the fact that 感 is the fourth entry).
        dict.add_entry("かんj", "感");
        for word in ["缶", "勘", "間", "感", "観"] {
            dict.add_entry("かん", word);
        }
        dict.add_entry("かんじ", "漢字");
        dict.add_entry("かんじ", "幹事");
        dict
    }

    #[test]
    fn okuri_ari_conversion_puts_the_okuri_ari_key_candidate_first() {
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(realistic_mock_dictionary()));

        let committed = commit_then_reselect(&mut ctx, "kanJi");
        assert_eq!(committed, "感じ");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(
            displays,
            vec!["感じ", "かんじ", "カンジ", "ｋａｎＪｉ", "kanJi"]
        );
    }

    /// As in SKK, the capital decides where a sokuon belongs: on the second of the
    /// doubled letters it is the end of the stem (`ねっs`), on the first the start of
    /// the okurigana (`ねs`).
    #[test]
    fn the_capital_decides_whether_a_sokuon_belongs_to_the_stem_or_the_okurigana() {
        let mut dict = MockDictionary::new();
        dict.add_entry("ねっs", "熱");
        dict.add_entry("ねs", "寝");
        dict.add_entry("かt", "買");
        let dict = Arc::new(dict);
        for (input, expected) in [
            ("NesSuru", "熱する"),
            ("nesSuru", "熱する"),
            ("NesSita", "熱した"),
            ("NeSsuru", "寝っする"),
            ("KaTta", "買った"),
        ] {
            let mut ctx = SekkaContext::new();
            ctx.add_dictionary(dict.clone());
            assert_eq!(commit_then_reselect(&mut ctx, input), expected, "{input}");
        }
    }

    #[test]
    fn okuri_ari_conversion_does_not_mix_in_candidates_of_the_okuri_nashi_reading_key() {
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(realistic_mock_dictionary()));

        commit_then_reselect(&mut ctx, "kanJi");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        for forbidden in ["缶じ", "勘じ", "間じ", "観じ", "漢字じ", "幹事じ"] {
            assert!(
                !displays.contains(&forbidden),
                "{} crept in: {:?}",
                forbidden,
                displays
            );
        }
    }

    /// D-74: okuri-ari conversion (`KanJi`) does no fuzzy search at all, so not one
    /// candidate derived from かん (缶/勘/間/感/観) appears. Where the existing
    /// `okuri_ari_conversion_does_not_mix_in_candidates_of_the_okuri_nashi_reading_key`
    /// checks only the spellings after 「じ」 is appended, this test confirms - using the
    /// bare spellings of かん - that the early return of D-74 keeps the bucket search from
    /// ever running.
    #[test]
    fn okuri_ari_conversion_shows_no_candidate_derived_from_kan() {
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(realistic_mock_dictionary()));

        commit_then_reselect(&mut ctx, "KanJi");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        for forbidden in ["缶", "勘", "間", "感", "観"] {
            assert!(
                !displays.contains(&forbidden),
                "{} crept in (a D-74 violation): {:?}",
                forbidden,
                displays
            );
        }
    }

    #[test]
    fn okuri_nashi_conversion_does_not_mix_in_okuri_ari_key_candidates() {
        // D-77: 「行い」 (おこない, canonical romaji okonai) was among the candidates in the
        // old version of this test through kana-to-kana fuzzy search at threshold 0.8, but
        // with romaji-to-romaji search at threshold 0.94 (as upstream) it disappears,
        // because jaro_winkler("okonau", "okonai") = 0.9333... (measured) is below 0.94. The
        // core of this test - that okuri-ari keys never creep in (おこなw/u/i/t/o/h/e/c end
        // in an ASCII letter and are excluded from the index, so they can never become
        // candidates) - is unchanged, so only that assertion is kept.
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(realistic_mock_dictionary()));

        commit_then_reselect(&mut ctx, "Okonau");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert!(!displays.contains(&"行"));
        assert!(!displays.contains(&"行な"));
    }

    #[test]
    fn candidate_spellings_do_not_duplicate_in_a_realistic_setup() {
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(realistic_mock_dictionary()));

        let committed = commit_then_reselect(&mut ctx, "OkonaU");
        assert_eq!(committed, "行う");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(
            displays,
            vec![
                "行う",
                "行なう",
                "おこなう",
                "オコナウ",
                "ＯｋｏｎａＵ",
                "OkonaU"
            ]
        );
    }

    #[test]
    fn the_same_spelling_in_several_dictionaries_yields_one_candidate() {
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(realistic_mock_dictionary()));
        // In addition to the master dictionary, a second dictionary standing in for a user dictionary with the same spelling 「行」.
        let mut dict2 = MockDictionary::new();
        dict2.add_entry("おこなu", "行");
        ctx.add_dictionary(Arc::new(dict2));

        let committed = commit_then_reselect(&mut ctx, "OkonaU");
        assert_eq!(committed, "行う");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(
            displays,
            vec![
                "行う",
                "行なう",
                "おこなう",
                "オコナウ",
                "ＯｋｏｎａＵ",
                "OkonaU"
            ]
        );
    }

    #[test]
    fn deduplication_keeps_the_higher_last_selected_and_score() {
        let mut ctx = SekkaContext::new();
        let mut dict1 = MockDictionary::new();
        dict1.add_entry("かんj", "感");
        ctx.add_dictionary(Arc::new(dict1));
        let mut dict2 = MockDictionary::new();
        dict2.add_entry_with_last_selected("かんj", "感", 7);
        ctx.add_dictionary(Arc::new(dict2));

        commit_then_reselect(&mut ctx, "kanJi");

        let matches: Vec<&Candidate> = ctx
            .get_candidates()
            .iter()
            .filter(|c| c.display == "感じ")
            .collect();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].last_selected, 7);
        assert_eq!(matches[0].score, 1.0);
    }

    #[test]
    fn merge_candidate_does_not_carry_a_fuzzy_last_selected_into_an_exact_match() {
        // D-147: a fuzzy-stage duplicate (tier 1/2) of an exact match (tier 0) must
        // not lift the exact match's last_selected. Calls `merge_candidate` directly
        // (through `use super::*`) rather than going through a dictionary lookup,
        // to pin the merge rule itself regardless of push order.
        let mut all: Vec<Candidate> = Vec::new();
        let mut seen: HashMap<String, usize> = HashMap::new();

        merge_candidate(
            &mut all,
            &mut seen,
            Candidate {
                display: "角".to_string(),
                reading: "かく".to_string(),
                kind: CandidateKind::Kanji,
                score: 1.0,
                last_selected: 0,
                tier: 0,
                learn_pair: Some(("かく".to_string(), "角".to_string())),
            },
        );
        merge_candidate(
            &mut all,
            &mut seen,
            Candidate {
                display: "角".to_string(),
                reading: "かど".to_string(),
                kind: CandidateKind::Kanji,
                score: 1.0,
                last_selected: 5,
                tier: 1,
                learn_pair: Some(("かど".to_string(), "角".to_string())),
            },
        );

        assert_eq!(all.len(), 1);
        assert_eq!(
            all[0].last_selected, 0,
            "a fuzzy-stage last_selected (learned under a different reading) must not be carried into the exact match"
        );
        assert_eq!(all[0].tier, 0);
        assert_eq!(
            all[0].learn_pair,
            Some(("かく".to_string(), "角".to_string())),
            "learn_pair stays first-wins even across the stage boundary"
        );
    }

    #[test]
    fn merge_candidate_folds_last_selected_by_maximum_within_the_same_stage() {
        // D-147/D-148: duplicates that share the same match stage still fold their
        // last_selected by maximum, exactly as before D-147. Tier 1 and tier 2 share
        // the fuzzy stage, so a tier-1/tier-2 duplicate also folds by maximum.
        let mut all: Vec<Candidate> = Vec::new();
        let mut seen: HashMap<String, usize> = HashMap::new();

        merge_candidate(
            &mut all,
            &mut seen,
            Candidate {
                display: "漢字".to_string(),
                reading: "かんじ".to_string(),
                kind: CandidateKind::Kanji,
                score: 1.0,
                last_selected: 0,
                tier: 0,
                learn_pair: None,
            },
        );
        merge_candidate(
            &mut all,
            &mut seen,
            Candidate {
                display: "漢字".to_string(),
                reading: "かんじ".to_string(),
                kind: CandidateKind::Kanji,
                score: 1.0,
                last_selected: 7,
                tier: 0,
                learn_pair: None,
            },
        );
        merge_candidate(
            &mut all,
            &mut seen,
            Candidate {
                display: "幹事".to_string(),
                reading: "かんじ".to_string(),
                kind: CandidateKind::Kanji,
                score: 1.0,
                last_selected: 2,
                tier: 1,
                learn_pair: None,
            },
        );
        merge_candidate(
            &mut all,
            &mut seen,
            Candidate {
                display: "幹事".to_string(),
                reading: "かんじ".to_string(),
                kind: CandidateKind::Kanji,
                score: 0.95,
                last_selected: 4,
                tier: 2,
                learn_pair: None,
            },
        );

        let kanji = all.iter().find(|c| c.display == "漢字").unwrap();
        assert_eq!(kanji.last_selected, 7);
        assert_eq!(kanji.tier, 0);

        let kanji_ = all.iter().find(|c| c.display == "幹事").unwrap();
        assert_eq!(
            kanji_.last_selected, 4,
            "tier 1 and tier 2 share the fuzzy stage, so they still fold by maximum"
        );
        assert_eq!(
            kanji_.tier, 1,
            "tier folds to the minimum of the involved candidates (D-147, Pitfall 7)"
        );
    }

    #[test]
    fn merge_candidate_takes_the_exact_match_last_selected_and_tier_when_an_exact_match_arrives_after_a_fuzzy_one(
    ) {
        // D-147/D-148 (Pitfall 2/7): the reverse push order (fuzzy, then exact) is
        // not reachable through the current `lookup_dictionary` call order (tier 0
        // -> 1 -> 2, Open Items Resolved 4 of 08-RESEARCH.md), but `merge_candidate`
        // must not depend on that order to produce the correct result: only the
        // exact match's last_selected and tier survive, and score still folds by
        // maximum.
        let mut all: Vec<Candidate> = Vec::new();
        let mut seen: HashMap<String, usize> = HashMap::new();

        merge_candidate(
            &mut all,
            &mut seen,
            Candidate {
                display: "角".to_string(),
                reading: "かど".to_string(),
                kind: CandidateKind::Kanji,
                score: 0.95,
                last_selected: 5,
                tier: 2,
                learn_pair: Some(("かど".to_string(), "角".to_string())),
            },
        );
        merge_candidate(
            &mut all,
            &mut seen,
            Candidate {
                display: "角".to_string(),
                reading: "かく".to_string(),
                kind: CandidateKind::Kanji,
                score: 1.0,
                last_selected: 1,
                tier: 0,
                learn_pair: Some(("かく".to_string(), "角".to_string())),
            },
        );

        assert_eq!(all.len(), 1);
        assert_eq!(
            all[0].tier, 0,
            "tier folds to the minimum (the exact match's tier), Pitfall 7"
        );
        assert_eq!(
            all[0].last_selected, 1,
            "only the exact match's own last_selected survives when it arrives after a fuzzy duplicate"
        );
        assert_eq!(all[0].score, 1.0, "score still folds by maximum");
        assert_eq!(
            all[0].learn_pair,
            Some(("かく".to_string(), "角".to_string())),
            "learn_pair also takes the exact match's own reading when it arrives after a fuzzy duplicate (D-147)"
        );
    }

    #[test]
    fn the_4_mandatory_fallbacks_stay_within_the_first_10_in_a_realistic_setup() {
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(realistic_mock_dictionary()));

        commit_then_reselect(&mut ctx, "OkonaU");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .take(10)
            .map(|c| c.display.as_str())
            .collect();
        for fallback in ["おこなう", "オコナウ", "ＯｋｏｎａＵ", "OkonaU"] {
            assert!(
                displays[..10.min(displays.len())].contains(&fallback),
                "{} is not among the first 10: {:?}",
                fallback,
                displays
            );
        }
    }

    #[test]
    fn pins_the_candidate_lists_of_branches_2_and_5_in_a_realistic_setup() {
        // Pins, in order, the candidate lists of branch 2 (uppercase head, okurigana
        // marker) and branch 5 (all lowercase) as they were before the dispatcher was
        // introduced, in a realistic setup (several dictionary keys, fuzzy search results
        // included) - a characterization test guaranteeing that not one entry changes
        // across the introduction of the dispatcher (D-24).
        //
        // D-77 (measured in 02.1-02 Task 2): 「缶/勘/間/感/観」 (かん, canonical romaji
        // "kan", 3 characters) were among the candidates in the old version through
        // kana-to-kana fuzzy search (threshold 0.8), but with romaji-to-romaji search and
        // the length-difference cutoff (min/max >= 0.70) they are dropped by
        // roman_index::length_ok(5, 3) = (100*3=300) < (70*5=350) (the query "kanji" is 5
        // characters, the romaji of 「かん」 is 3).
        //
        // 03.1-02 (this plan; the measurement record of D-89 (2)): through SymSpell path 2
        // (one delete variant of `symspell::delete_variants("かんじ")`, 「かん」, hits a real
        // dictionary key at distance 1), 「缶/勘/間/感/観」 came back as tier-1 candidates.
        // The same words D-77 dropped from romaji-to-romaji JW (tier 2) are picked up, as
        // upstream does, by SymSpell (tier 1), which measures edit distance between kana -
        // the result of MockDictionary faithfully exercising path 2 of upstream
        // `sekka-symspell-search` (exactly as RESEARCH.md Pitfall 1 predicted). The first
        // candidate (the leading element; kanji -> 「かんじ」 / Kanji -> 「漢字」) is unchanged
        // in both cases, so this is handled by updating the expected values only (D-89 (3):
        // consult the user only when the first candidate changes; not the case here). The
        // expected values are taken straight from the actual `cargo test` output (never
        // written from guesswork).

        // Branch 5: all lowercase (かんじ has 漢字/幹事 plus the 5 かん entries from SymSpell path 2).
        let mut ctx_kanji = SekkaContext::new();
        ctx_kanji.add_dictionary(Arc::new(realistic_mock_dictionary()));
        commit_then_reselect(&mut ctx_kanji, "kanji");
        let displays_kanji: Vec<&str> = ctx_kanji
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(
            displays_kanji,
            vec![
                "かんじ",
                "カンジ",
                "ｋａｎｊｉ",
                "kanji",
                "漢字",
                "幹事",
                "缶",
                "勘",
                "間",
                "感",
                "観"
            ]
        );

        // Branch 2: uppercase head (the same 5 かん entries from SymSpell path 2 land inside
        // the dictionary group, right after the tier-0 漢字/幹事 and before the fallbacks).
        let mut ctx_kanji_upper = SekkaContext::new();
        ctx_kanji_upper.add_dictionary(Arc::new(realistic_mock_dictionary()));
        commit_then_reselect(&mut ctx_kanji_upper, "Kanji");
        let displays_kanji_upper: Vec<&str> = ctx_kanji_upper
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(
            displays_kanji_upper,
            vec![
                "漢字",
                "幹事",
                "缶",
                "勘",
                "間",
                "感",
                "観",
                "かんじ",
                "カンジ",
                "Ｋａｎｊｉ",
                "Kanji"
            ]
        );

        // Branch 2: okurigana marker (the longest list, where the several おこなw/u keys and
        // fuzzy search are all involved).
        let mut ctx_okona = SekkaContext::new();
        ctx_okona.add_dictionary(Arc::new(realistic_mock_dictionary()));
        commit_then_reselect(&mut ctx_okona, "OkonaU");
        let displays_okona: Vec<&str> = ctx_okona
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(
            displays_okona,
            vec![
                "行う",
                "行なう",
                "おこなう",
                "オコナウ",
                "ＯｋｏｎａＵ",
                "OkonaU"
            ]
        );
    }

    // === SymSpell tier 1 (03.1-01, path 4 only) ===

    /// The single path that removes the root cause of D-82: write a real-format dictionary
    /// file with `write_dict`, mmap it with `ImmutableFileDict::open`, and typing
    /// `Konnitiha` (whose kana conversion is 「こんいちは」) through `SekkaContext` finds
    /// 「こんにちは」 via SymSpell path 4 (they share the delete variant 「こんちは」), pushes
    /// it as a tier-1 candidate and reaches the first candidate 「今日は」 (the test name is
    /// chosen so it can be run alone with `cargo test --lib kunrei_konnitiha`).
    #[test]
    fn kunrei_konnitiha_becomes_kyouha_through_the_real_dictionary_format() {
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let mut entries: BTreeMap<String, Vec<DictEntry>> = BTreeMap::new();
        entries.insert("こんにちは".to_string(), vec![DictEntry::new("今日は")]);
        let path = tmp.path().join("test.dict");
        dict_format::write_dict(&path, &entries).expect("write_dict failed");
        let dict = ImmutableFileDict::open(&path).expect("failed to open the dictionary");

        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        let committed = commit_then_reselect(&mut ctx, "Konnitiha");
        assert_eq!(committed, "今日は");
    }

    /// D-74: the SymSpell layer does not run at all for okuri-ari conversion (a non-empty
    /// `okuri_romaji`), because it is inserted after the existing early return. Calling
    /// `lookup_dictionary` directly with a non-empty `okuri_romaji` against the same
    /// 「こんにちは」 dictionary confirms that neither exact matching nor SymSpell runs and the
    /// candidates come back empty.
    #[test]
    fn the_symspell_layer_does_not_run_for_okuri_ari_conversion() {
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let mut entries: BTreeMap<String, Vec<DictEntry>> = BTreeMap::new();
        entries.insert("こんにちは".to_string(), vec![DictEntry::new("今日は")]);
        let path = tmp.path().join("test.dict");
        dict_format::write_dict(&path, &entries).expect("write_dict failed");
        let dict = ImmutableFileDict::open(&path).expect("failed to open the dictionary");

        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        let candidates = ctx.lookup_dictionary("konnitiha", "こんいちは", "", "a");
        assert!(
            candidates.is_empty(),
            "for okuri-ari conversion SymSpell should not run and candidates should be empty: {:?}",
            candidates.iter().map(|c| &c.display).collect::<Vec<_>>()
        );
    }

    // === The four SymSpell paths and the upstream-conformant sort (03.1-02) ===

    // The romaji query is always "zzz". `BTreeMap::range("zz"..)` sorts after every
    // canonical Hepburn romaji in the dictionary index (which all start with a lowercase
    // letter), so the romaji fuzzy search via `roman_index::query_prefix` (tier 2) always
    // returns an empty bucket and SymSpell (tier 1) can be verified without any
    // interference from the romaji layer.

    /// Path 2: a delete variant of `stem_kana` is itself a dictionary key (distance fixed
    /// at 1). The delete variant 「かん」 of the query 「かんじ」 is itself a dictionary key, so
    /// it is picked up at distance 1 without going through index-hit recomputation.
    #[test]
    fn symspell_path_2_a_query_delete_variant_that_is_a_dictionary_key_is_picked_up_at_distance_1()
    {
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let mut entries: BTreeMap<String, Vec<DictEntry>> = BTreeMap::new();
        entries.insert("かん".to_string(), vec![DictEntry::new("缶")]);
        let path = tmp.path().join("test.dict");
        dict_format::write_dict(&path, &entries).expect("write_dict failed");
        let dict = ImmutableFileDict::open(&path).expect("failed to open the dictionary");

        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        let candidates = ctx.lookup_dictionary("zzz", "かんじ", "", "");
        let displays: Vec<&str> = candidates.iter().map(|c| c.display.as_str()).collect();
        assert_eq!(
            displays,
            vec!["缶"],
            "path 2 (a delete variant that is itself a dictionary key) should pick it up at distance 1: {:?}",
            displays
        );
    }

    /// Path 3: `stem_kana` itself hits the index as "somebody's delete variant" (the case
    /// where the dictionary key is one character longer than the query). For the query
    /// 「とうきょ」, the dictionary key 「とうきょう」 is picked up through the index.
    #[test]
    fn symspell_path_3_a_dictionary_key_one_character_longer_is_picked_up_through_the_index() {
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let mut entries: BTreeMap<String, Vec<DictEntry>> = BTreeMap::new();
        entries.insert("とうきょう".to_string(), vec![DictEntry::new("東京")]);
        let path = tmp.path().join("test.dict");
        dict_format::write_dict(&path, &entries).expect("write_dict failed");
        let dict = ImmutableFileDict::open(&path).expect("failed to open the dictionary");

        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        let candidates = ctx.lookup_dictionary("zzz", "とうきょ", "", "");
        let displays: Vec<&str> = candidates.iter().map(|c| c.display.as_str()).collect();
        assert_eq!(
            displays,
            vec!["東京"],
            "path 3 (the query hits the index) should pick it up: {:?}",
            displays
        );
    }

    /// Path 4: a delete variant of `stem_kana` hits the index (the substitution case). The
    /// query 「かんじ」 and the dictionary key 「かんj」 share the delete variant 「かん」.
    #[test]
    fn symspell_path_4_a_single_character_substitution_is_picked_up_through_the_index() {
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let mut entries: BTreeMap<String, Vec<DictEntry>> = BTreeMap::new();
        entries.insert("かんj".to_string(), vec![DictEntry::new("感")]);
        let path = tmp.path().join("test.dict");
        dict_format::write_dict(&path, &entries).expect("write_dict failed");
        let dict = ImmutableFileDict::open(&path).expect("failed to open the dictionary");

        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        let candidates = ctx.lookup_dictionary("zzz", "かんじ", "", "");
        let displays: Vec<&str> = candidates.iter().map(|c| c.display.as_str()).collect();
        assert_eq!(
            displays,
            vec!["感"],
            "path 4 (a delete variant hits the index; substitution) should pick it up: {:?}",
            displays
        );
    }

    /// A transposition hits the index but is not accepted because its edit distance is 2.
    /// The query 「あいう」 and the dictionary key 「あうい」 share the delete variants 「あい」 and
    /// 「あう」 and do hit the index, but the recomputation with `strsim::levenshtein` finds
    /// distance 2 and drops them.
    #[test]
    fn keys_at_symspell_distance_2_are_not_picked_up() {
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let mut entries: BTreeMap<String, Vec<DictEntry>> = BTreeMap::new();
        entries.insert("あうい".to_string(), vec![DictEntry::new("試")]);
        let path = tmp.path().join("test.dict");
        dict_format::write_dict(&path, &entries).expect("write_dict failed");
        let dict = ImmutableFileDict::open(&path).expect("failed to open the dictionary");

        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        let candidates = ctx.lookup_dictionary("zzz", "あいう", "", "");
        assert!(
            candidates.is_empty(),
            "a key at distance 2 should be dropped by the recomputation even when it hits the index: {:?}",
            candidates.iter().map(|c| &c.display).collect::<Vec<_>>()
        );
    }

    /// D-94: within the same distance (1), okuri-ari conventional keys (ending in an ASCII
    /// letter) come last. For the query 「かんじ」, 「かん」 (not okuri-ari), picked up by path 2,
    /// comes before 「かんj」 (okuri-ari), picked up by path 4.
    #[test]
    fn symspell_sorts_okuri_ari_keys_last_within_the_same_distance() {
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let mut entries: BTreeMap<String, Vec<DictEntry>> = BTreeMap::new();
        entries.insert("かん".to_string(), vec![DictEntry::new("缶")]);
        entries.insert("かんj".to_string(), vec![DictEntry::new("感")]);
        let path = tmp.path().join("test.dict");
        dict_format::write_dict(&path, &entries).expect("write_dict failed");
        let dict = ImmutableFileDict::open(&path).expect("failed to open the dictionary");

        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        let candidates = ctx.lookup_dictionary("zzz", "かんじ", "", "");
        let displays: Vec<&str> = candidates.iter().map(|c| c.display.as_str()).collect();
        assert_eq!(
            displays,
            vec!["缶", "感"],
            "candidates from a non-okuri-ari key should come before those from an okuri-ari key: {:?}",
            displays
        );
    }

    /// D-97: no cap is placed on the SymSpell layer. With a dictionary holding 10 keys at
    /// distance 1, all 10 become candidates. The 10 are picked up from the query 「あい」 at
    /// distance 1 through path 4 (they share the delete variant 「い」).
    #[test]
    fn no_cap_is_placed_on_the_symspell_count() {
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let mut entries: BTreeMap<String, Vec<DictEntry>> = BTreeMap::new();
        let first_chars = ["い", "う", "え", "お", "か", "き", "く", "け", "こ", "さ"];
        for c in first_chars.iter() {
            let key = format!("{}い", c);
            let display = format!("{}い_candidate", c);
            entries.insert(key, vec![DictEntry::new(display)]);
        }
        let path = tmp.path().join("test.dict");
        dict_format::write_dict(&path, &entries).expect("write_dict failed");
        let dict = ImmutableFileDict::open(&path).expect("failed to open the dictionary");

        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        let candidates = ctx.lookup_dictionary("zzz", "あい", "", "");
        assert_eq!(
            candidates.len(),
            10,
            "all 10 keys at distance 1 should become candidates, with no cap: {:?}",
            candidates.iter().map(|c| &c.display).collect::<Vec<_>>()
        );
    }

    /// Determinism: calling `lookup_dictionary` twice with the same dictionary and the same
    /// input returns the SymSpell-derived candidates in exactly the same order.
    #[test]
    fn the_symspell_order_is_deterministic() {
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let mut entries: BTreeMap<String, Vec<DictEntry>> = BTreeMap::new();
        entries.insert("かん".to_string(), vec![DictEntry::new("缶")]);
        entries.insert("かんj".to_string(), vec![DictEntry::new("感")]);
        entries.insert("かんじゃ".to_string(), vec![DictEntry::new("患者")]);
        let path = tmp.path().join("test.dict");
        dict_format::write_dict(&path, &entries).expect("write_dict failed");
        let dict = ImmutableFileDict::open(&path).expect("failed to open the dictionary");

        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        let displays_of = |ctx: &SekkaContext| -> Vec<String> {
            ctx.lookup_dictionary("zzz", "かんじ", "", "")
                .iter()
                .map(|c| c.display.clone())
                .collect()
        };

        let first = displays_of(&ctx);
        let second = displays_of(&ctx);
        assert_eq!(
            first, second,
            "looking up the same input twice should return exactly the same order: {:?} vs {:?}",
            first, second
        );
    }

    /// Builds a context over an `ImmutableFileDict` (with a SymSpell index, so paths 3 and 4
    /// run) holding one display per kana key.
    fn symspell_order_context(tmp: &Path, keys: &[(&str, &str)]) -> SekkaContext {
        let mut entries: BTreeMap<String, Vec<DictEntry>> = BTreeMap::new();
        for (key, display) in keys {
            entries.insert(key.to_string(), vec![DictEntry::new(*display)]);
        }
        let path = tmp.join("test.dict");
        dict_format::write_dict(&path, &entries).expect("write_dict failed");
        let dict = ImmutableFileDict::open(&path).expect("failed to open the dictionary");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));
        ctx
    }

    /// The full tier-1 order on a dictionary mixing trailing-extension keys (one whose added
    /// kana has a one-letter romaji and one whose added kana has a two-letter romaji),
    /// substitution keys, a deletion key and an okuri-ari key: trailing extensions first
    /// (shorter romaji distance first), then the rest by romaji distance and length
    /// difference, with the okuri-ari key last. The previous order (length difference
    /// first) put the substitution keys ahead of the extensions.
    #[test]
    fn symspell_tier_1_full_order_on_a_mixed_dictionary() {
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let ctx = symspell_order_context(
            tmp.path(),
            &[
                ("か", "deletion"),
                ("かし", "substitution_shi"),
                ("かす", "substitution_su"),
                ("かさい", "extension_i"),
                ("かさね", "extension_ne"),
                ("かさj", "okuri_ari"),
            ],
        );

        let candidates = ctx.lookup_dictionary("zzz", "かさ", "", "");
        let displays: Vec<&str> = candidates.iter().map(|c| c.display.as_str()).collect();
        assert_eq!(
            displays,
            vec![
                "extension_i",
                "extension_ne",
                "substitution_su",
                "substitution_shi",
                "deletion",
                "okuri_ari",
            ],
            "tier 1 should be: extensions (by romaji distance) -> others (by romaji distance, then length difference) -> okuri-ari: {:?}",
            displays
        );
    }

    /// E1: keys tied on every new stage (all trailing extensions with the same romaji
    /// distance and length difference) fall back to ascending kana key, and two lookups
    /// return exactly the same order.
    #[test]
    fn symspell_ties_under_the_new_order_fall_back_to_ascending_kana_key() {
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let ctx = symspell_order_context(
            tmp.path(),
            &[
                ("かさお", "D"),
                ("かさえ", "C"),
                ("かさい", "B"),
                ("かさあ", "A_last_display"),
            ],
        );

        let lookup = || -> Vec<String> {
            ctx.lookup_dictionary("zzz", "かさ", "", "")
                .iter()
                .map(|c| c.display.clone())
                .collect()
        };
        let first = lookup();
        assert_eq!(
            first,
            vec!["A_last_display", "B", "C", "D"],
            "ties should be broken by ascending kana key: {:?}",
            first
        );
        let second = lookup();
        assert_eq!(first, second, "the order should be deterministic");
    }

    /// Keys holding non-kana characters (`#`, ASCII letters) at distance 1 pass through
    /// `kana_to_hepburn` unchanged: the sort neither panics nor varies between lookups.
    #[test]
    fn symspell_order_handles_non_kana_keys_without_panicking() {
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let ctx = symspell_order_context(
            tmp.path(),
            &[
                ("かさ#", "hash_extension"),
                ("#さ", "hash_substitution"),
                ("かa", "ascii_substitution"),
                ("かさb", "okuri_ari"),
                ("かさい", "extension_i"),
                ("かし", "substitution_shi"),
            ],
        );

        let lookup = || -> Vec<String> {
            ctx.lookup_dictionary("zzz", "かさ", "", "")
                .iter()
                .map(|c| c.display.clone())
                .collect()
        };
        let first = lookup();
        assert!(
            first.iter().any(|d| d == "extension_i"),
            "the kana extension key should still be a candidate: {:?}",
            first
        );
        let second = lookup();
        assert_eq!(first, second, "the order should be deterministic");
    }

    // === The symbol branch (branch 6, D-22 to D-25) ===

    #[test]
    fn the_dot_is_the_kana_kuten_whatever_the_dictionary_has_for_the_key() {
        // `.` is the kana 「。」 as `ka` is か, so the entries the dictionary has under
        // the key `.` are not looked up: they have rules of their own (`z,` `z.`).
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry(".", "．");
        dict.add_entry(".", "・");
        dict.add_entry(".", "。");
        dict.add_entry(".", "…");
        ctx.add_dictionary(Arc::new(dict));

        let committed = commit_then_reselect(&mut ctx, ".");
        assert_eq!(committed, "。");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(displays, vec!["。", "．", "."]);
    }

    #[test]
    fn the_comma_is_the_kana_touten_whatever_the_dictionary_has_for_the_key() {
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry(",", "，");
        dict.add_entry(",", "、");
        ctx.add_dictionary(Arc::new(dict));

        let committed = commit_then_reselect(&mut ctx, ",");
        assert_eq!(committed, "、");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(displays, vec!["、", "，", ","]);
    }

    #[test]
    fn a_mixed_buffer_produces_no_hiragana_candidate_and_falls_to_the_symbol_branch() {
        // D-26: one character the romaji table cannot convert (`3`) sends the input to
        // branch 6; the exact-match lookup misses and only the full-width and
        // half-width alphabet candidates remain.
        let mut ctx = SekkaContext::new();

        let committed = commit_then_reselect(&mut ctx, "ka.3");
        assert_eq!(committed, "ｋａ．３");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(displays, vec!["ｋａ．３", "ka.3"]);
    }

    #[test]
    fn the_symbol_branch_runs_no_fuzzy_search() {
        // D-23: branch 6 (symbols) is exact-match only. Even with another key that could
        // fuzzy-match (「!」, one character away, both accepted symbols of D-20) in the
        // dictionary, its value does not creep into the candidates.
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("@", "．");
        dict.add_entry("@", "・");
        dict.add_entry("@", "。");
        dict.add_entry("@", "…");
        dict.add_entry("!", "。"); // another key that could fuzzy-match
        ctx.add_dictionary(Arc::new(dict));

        commit_then_reselect(&mut ctx, "@");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(
            displays,
            vec!["．", "・", "。", "…", "＠", "@"],
            "there should be exactly 6: the 4 exact matches of the key @ plus the 2 alphabet candidates: {:?}",
            displays
        );
    }

    // === The digits-only branch (branch 3, D-21) ===

    #[test]
    fn digits_only_yields_exactly_4_candidates_on_ctrl_j() {
        // D-21/Pitfall 6: no dictionary is consulted at all. There are exactly 4 candidates,
        // #1 (full-width) -> the bare half-width digits -> #2 (per-digit kanji numerals) ->
        // #3 (positional kanji numerals) (no full-width/half-width alphabet candidates are
        // added - the same asymmetry as upstream emacs/sekka-henkan.el:273-279).
        let mut ctx = SekkaContext::new();
        let committed = commit_then_reselect(&mut ctx, "2023");
        assert_eq!(committed, "２０２３");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(
            displays,
            vec!["２０２３", "2023", "二〇二三", "二千二十三"],
            "the count should be exactly 4 (no alphabet candidates mixed in): {:?}",
            displays
        );
    }

    #[test]
    fn digit_leading_input_containing_uppercase_takes_branch_2() {
        // RESEARCH.md Pitfall 1: "2023Nen" contains uppercase, so it takes CaseBased
        // (branch 2). It gets the usual composition of dictionary lookup (number words
        // included) plus kana candidates plus alphabet candidates.
        assert_eq!(
            classify_input_shape("2023Nen"),
            InputShape::CaseBased,
            "digit-leading input containing uppercase should be CaseBased"
        );

        let mut ctx = SekkaContext::new();
        commit_then_reselect(&mut ctx, "2023Nen");
        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert!(
            displays.contains(&"2023ねん"),
            "branch 2 should produce the hiragana candidate (the reading as it is) when the dictionary has no match: {:?}",
            displays
        );
        assert!(
            displays.contains(&"2023Nen"),
            "branch 2 should produce the half-width alphabet candidate (the case as typed): {:?}",
            displays
        );
    }

    // === The digit-leading branch (branch 4, D-21) ===

    #[test]
    fn replace_digit_runs_with_hash_extracts_digit_runs_in_order_and_substitutes_hashes() {
        assert_eq!(
            replace_digit_runs_with_hash("2023nen"),
            ("#nen".to_string(), vec!["2023".to_string()])
        );
        assert_eq!(
            replace_digit_runs_with_hash("12;34"),
            ("#;#".to_string(), vec!["12".to_string(), "34".to_string()])
        );
    }

    #[test]
    fn substitute_sharp_markers_returns_none_on_a_count_mismatch() {
        // "#3年" has one # and num_runs also has one, so they match.
        assert_eq!(
            substitute_sharp_markers("#3年", &["2023".to_string()]),
            Some("二千二十三年".to_string())
        );
        // "#3年#3月" has two # but num_runs has one, so the count mismatch yields None (dropping the candidate).
        assert_eq!(
            substitute_sharp_markers("#3年#3月", &["2023".to_string()]),
            None
        );
        // Pairing by order of appearance: #1 and #2 map to different digit runs (by position, not by type value).
        assert_eq!(
            substitute_sharp_markers("#1年#2月", &["12".to_string(), "34".to_string()]),
            Some("１２年三四月".to_string())
        );
    }

    #[test]
    fn digit_leading_words_convert_through_hash_substituted_lookup_including_fuzzy_search() {
        // D-23 [correction]: branch 4 also flows through fuzzy search in addition to exact
        // matching, because upstream sekka-henkan--okuri-nashi-and-number reuses
        // sekka-henkan--okuri-nashi. This pins it with a dictionary layout imitating one
        // where #0/#1/#2/#3 all really exist under a reading key containing #ねん.
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("#ねん", "#3年");
        dict.add_entry("#ねん", "#1年");
        // A word containing two #: it must not appear in the candidate list for input with one digit run (2023nen).
        dict.add_entry("#ねん", "#3年#3月");
        ctx.add_dictionary(Arc::new(dict));

        commit_then_reselect(&mut ctx, "2023nen");
        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(
            displays,
            vec!["二千二十三年", "２０２３年", "２０２３ｎｅｎ", "2023nen"],
            "the first should be 二千二十三年, the second ２０２３年 and the last two the full-width/half-width alphabet: {:?}",
            displays
        );
    }

    #[test]
    fn with_two_digit_runs_a_two_marker_word_also_stays_a_candidate() {
        // Checking the positional pairing: "12;34" has two num_runs (["12","34"]), so a
        // dictionary word containing two # ("#1年#2月") matches on count and stays a candidate.
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("#;#", "#1年#2月");
        ctx.add_dictionary(Arc::new(dict));

        commit_then_reselect(&mut ctx, "12;34");
        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert!(
            displays.contains(&"１２年三四月"),
            "#1年#2月 should map # 1 -> 12 and # 2 -> 34 positionally: {:?}",
            displays
        );
    }

    /// The candidate display strings of `romaji` with a dictionary of `(reading, word)`
    fn displays_of(entries: &[(&str, &str)], romaji: &str) -> Vec<String> {
        let mut dict = MockDictionary::new();
        for (reading, word) in entries {
            dict.add_entry(reading, word);
        }
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));
        commit_then_reselect(&mut ctx, romaji);
        ctx.get_candidates()
            .iter()
            .map(|c| c.display.clone())
            .collect()
    }

    #[test]
    fn input_without_digits_never_shows_a_number_marker() {
        // `Sla` and `Sl` reach the reading `s#` through fuzzy search; `Syouwanen` is one
        // character away from `しょうわ#ねん`; `#nen` is an exact match in the symbol branch.
        let entries = [
            ("s#", "昭和#0年"),
            ("しょうわ#ねん", "昭和#1年"),
            ("#ねん", "#1年"),
            ("だい#", "第#3"),
        ];
        for romaji in ["Sla", "Sl", "S", "Syouwanen", "syouwanen", "Dai", "#nen"] {
            let displays = displays_of(&entries, romaji);
            assert!(
                !displays
                    .iter()
                    .any(|d| ["#0", "#1", "#3"].iter().any(|m| d.contains(m))),
                "{romaji}: a raw number marker is shown: {displays:?}"
            );
        }
    }

    #[test]
    fn a_marker_like_word_under_an_ordinary_reading_is_kept() {
        assert_eq!(displays_of(&[("わだい", "話題#1")], "Wadai")[0], "話題#1");
        // The words of the reading `#` itself: the marker goes, the plain sign stays.
        let displays = displays_of(&[("#", "#1"), ("#", "＃")], "#");
        assert_eq!(displays[0], "＃");
        assert!(!displays.contains(&"#1".to_string()), "{displays:?}");
    }

    #[test]
    fn uppercase_input_converts_digits_wherever_they_stand() {
        let entries = [
            ("だい#かい", "第#1回"),
            ("へいせい#ねん", "平成#0年"),
            ("#ねん", "#3年"),
            ("s#", "昭和#0年"),
            ("だい#", "第#3"),
        ];
        for (romaji, expected) in [
            ("Dai3kai", "第３回"),
            ("Dai3Kai", "第３回"),
            ("Heisei3nen", "平成3年"),
            ("Heisei3Nen", "平成3年"),
            ("2023Nen", "二千二十三年"),
            ("S50", "昭和50年"),
            ("Dai10", "第十"),
        ] {
            let displays = displays_of(&entries, romaji);
            assert_eq!(displays[0], expected, "{romaji}: {displays:?}");
            assert!(
                !displays.iter().any(|d| d.contains('#')),
                "{romaji}: {displays:?}"
            );
        }
    }

    #[test]
    fn a_word_filed_with_its_digits_comes_before_the_number_words() {
        let displays = displays_of(&[("f1", "Ｆ１"), ("f#", "第#0F")], "F1");
        assert_eq!(displays[..2], ["Ｆ１", "第1F"], "{displays:?}");
    }

    #[test]
    fn an_abbreviation_with_digits_matches_only_exactly() {
        let entries = [("h#", "平成#0年")];
        assert_eq!(displays_of(&entries, "H2")[0], "平成2年");
        let displays = displays_of(&entries, "H2O");
        assert!(!displays.contains(&"平成2年".to_string()), "{displays:?}");
    }

    #[test]
    fn number_words_that_read_the_same_become_one_candidate() {
        let entries = [("#えん", "#0円"), ("#えん", "#8円"), ("#えん", "#3円")];
        assert_eq!(
            displays_of(&entries, "500en"),
            ["500円", "五百円", "５００ｅｎ", "500en"]
        );
        assert_eq!(
            displays_of(&entries, "1000en"),
            ["1000円", "1,000円", "千円", "１０００ｅｎ", "1000en"]
        );
    }

    #[test]
    fn learning_a_number_word_from_uppercase_input_records_the_raw_word() {
        let mut master = MockDictionary::new();
        master.add_entry("だい#かい", "第#1回");
        master.add_entry("だい#かい", "第#3回");
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );
        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(master), user_dict.clone()]);

        commit_then_reselect(&mut ctx, "Dai3kai");
        ctx.next_candidate();
        ctx.confirm();
        assert!(ctx.flush_last_commit());
        assert_eq!(ctx.poll_output().as_deref(), Some("第三回"));

        let entries = user_dict.lookup("だい#かい").expect("lookup failed");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].word, "第#3回");
        // The choice carries over to another number.
        assert_eq!(commit_then_reselect(&mut ctx, "Dai4kai"), "第四回");
    }

    #[test]
    fn uppercase_input_with_no_dictionary_match_puts_hiragana_first() {
        let mut ctx = SekkaContext::new();
        let committed = commit_then_reselect(&mut ctx, "Kanji");
        assert_eq!(committed, "かんじ");

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(displays, vec!["かんじ", "カンジ", "Ｋａｎｊｉ", "Kanji"]);
    }

    #[test]
    fn a_dictionary_katakana_word_comes_before_the_generated_hiragana() {
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("かんじ", "カンジ");
        ctx.add_dictionary(Arc::new(dict));

        commit_then_reselect(&mut ctx, "Kanji");

        let candidates = ctx.get_candidates();
        assert_eq!(candidates[0].display, "カンジ");
        assert_eq!(candidates[0].kind, CandidateKind::Kanji);
        assert_eq!(candidates[1].display, "かんじ");
        assert_eq!(candidates[1].kind, CandidateKind::Hiragana);
    }

    // === Direct switching during reselection (D-09) ===

    #[test]
    fn a_direct_switch_moves_to_the_first_candidate_of_each_kind() {
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("かんじ", "漢字");
        dict.add_entry("かんじ", "感じ");
        ctx.add_dictionary(Arc::new(dict));

        commit_then_reselect(&mut ctx, "Kanji");
        assert_eq!(ctx.get_candidate_index(), 0);

        // Candidate order: 漢字(0), 感じ(1), かんじ(2), カンジ(3), Ｋａｎｊｉ(4), Kanji(5)
        assert!(ctx.select_hankaku());
        assert_eq!(ctx.get_candidate_index(), 5);
        assert_eq!(ctx.get_preedit(), "Kanji");

        assert!(ctx.select_zenkaku());
        assert_eq!(ctx.get_candidate_index(), 4);
        assert_eq!(ctx.get_preedit(), "Ｋａｎｊｉ");

        assert!(ctx.select_katakana());
        assert_eq!(ctx.get_candidate_index(), 3);
        assert_eq!(ctx.get_preedit(), "カンジ");

        assert!(ctx.select_hiragana());
        assert_eq!(ctx.get_candidate_index(), 2);
        assert_eq!(ctx.get_preedit(), "かんじ");

        assert!(ctx.select_kanji());
        assert_eq!(ctx.get_candidate_index(), 0);
        assert_eq!(ctx.get_preedit(), "漢字");
    }

    #[test]
    fn select_kanji_moves_to_the_trailing_kanji_candidate_in_all_lowercase() {
        let mut ctx = SekkaContext::new();
        let mut dict = MockDictionary::new();
        dict.add_entry("かんじ", "漢字");
        ctx.add_dictionary(Arc::new(dict));

        commit_then_reselect(&mut ctx, "kanji");

        // Candidate order: かんじ(0), カンジ(1), ｋａｎｊｉ(2), kanji(3), 漢字(4)
        assert!(ctx.select_kanji());
        assert_eq!(ctx.get_candidate_index(), 4);
        assert_eq!(ctx.get_preedit(), "漢字");
    }

    #[test]
    fn direct_switch_changes_nothing_when_the_kind_is_absent() {
        let mut ctx = SekkaContext::new();
        commit_then_reselect(&mut ctx, "Kanji");
        assert_eq!(ctx.get_candidate_index(), 0);

        // With no dictionary there is no Kanji/KanjiWithOkuri candidate.
        let selected = ctx.select_kanji();
        assert!(!selected);
        assert_eq!(ctx.get_candidate_index(), 0);
    }

    #[test]
    fn direct_switch_does_nothing_in_the_input_state() {
        let mut ctx = SekkaContext::new();
        assert_eq!(ctx.state(), ConversionState::Input);

        assert!(!ctx.select_kanji());
        assert!(!ctx.select_hiragana());
        assert!(!ctx.select_katakana());
        assert!(!ctx.select_hankaku());
        assert!(!ctx.select_zenkaku());
    }

    // === Committing romaji as it is, and BackSpace (D-03) ===

    #[test]
    fn committing_romaji_as_is_flushes_the_unsent_staged_candidate_first() {
        let mut ctx = SekkaContext::new();
        ctx.process_key('a', false);
        ctx.process_key('\0', true);
        assert!(ctx.poll_output().is_none());
        assert!(ctx.last_commit.is_some());

        // Character input flushes the unsent staged candidate (D-12).
        ctx.process_key('k', false);
        assert_eq!(ctx.poll_output(), Some("あ".to_string()));
        assert!(ctx.last_commit.is_none());

        let committed = ctx.commit_raw_romaji();
        assert!(committed);
        assert_eq!(ctx.poll_output(), Some("k".to_string()));
        assert_eq!(ctx.get_preedit(), "");
    }

    #[test]
    fn commit_with_trailing_char_appends_to_whatever_this_key_event_committed() {
        // D-158. Case (b) fixes the double-flush trap (Pitfall 2): the caller
        // (dispatch_input in capi.rs) already ran the single D-12 flush point for
        // this key event before calling here, so by the time
        // commit_with_trailing_char runs, `committed_output` may already hold the
        // commit-display word and `commit_raw_romaji`'s own internal flush finds
        // nothing left. Deciding whether to append by `committed_output` (not by
        // `commit_raw_romaji`'s return value) is what makes this case correct.

        // (a) A plain romaji buffer ("Ctrl") gets the character appended.
        let mut ctx = SekkaContext::new();
        for ch in "Ctrl".chars() {
            ctx.process_key(ch, false);
        }
        assert!(ctx.commit_with_trailing_char('+'));
        assert_eq!(ctx.poll_output(), Some("Ctrl+".to_string()));
        assert_eq!(ctx.get_preedit(), "");

        // (b) The commit-display word ("あ"), already flushed by the caller before
        // commit_with_trailing_char runs, gets the character appended too.
        let mut ctx = SekkaContext::new();
        ctx.process_key('a', false);
        ctx.process_key('\0', true);
        assert!(ctx.flush_last_commit());
        assert!(ctx.commit_with_trailing_char('('));
        assert_eq!(ctx.poll_output(), Some("あ(".to_string()));
        assert!(ctx.poll_output().is_none());

        // (c) Nothing to commit: returns false and produces no output.
        let mut ctx = SekkaContext::new();
        assert!(!ctx.commit_with_trailing_char('+'));
        assert!(ctx.poll_output().is_none());
    }

    #[test]
    fn commit_alt_passthrough_char_commits_even_with_nothing_else_to_commit() {
        // D-185. Same three shapes as the D-158 test above, but the character is
        // committed even when there is nothing else to commit.

        // (a) An empty context: the character is committed alone.
        let mut ctx = SekkaContext::new();
        ctx.commit_alt_passthrough_char('d');
        assert_eq!(ctx.poll_output(), Some("d".to_string()));
        assert!(ctx.poll_output().is_none());

        // (b) A romaji buffer ("Kanj") gets the character appended and is cleared.
        let mut ctx = SekkaContext::new();
        for ch in "Kanj".chars() {
            ctx.process_key(ch, false);
        }
        ctx.commit_alt_passthrough_char('d');
        assert_eq!(ctx.poll_output(), Some("Kanjd".to_string()));
        assert_eq!(ctx.get_preedit(), "");

        // (c) The commit-display word ("あ"), already flushed by the caller, gets the
        // character appended; the flush itself is unchanged.
        let mut ctx = SekkaContext::new();
        ctx.process_key('a', false);
        ctx.process_key('\0', true);
        assert!(ctx.flush_last_commit());
        ctx.commit_alt_passthrough_char('d');
        assert_eq!(ctx.poll_output(), Some("あd".to_string()));
        assert!(ctx.poll_output().is_none());
    }

    #[test]
    fn backspace_returns_false_with_an_empty_buffer_and_no_staged_candidate() {
        let mut ctx = SekkaContext::new();
        assert!(!ctx.backspace());
    }

    #[test]
    fn backspace_in_the_commit_display_state_reverts_to_the_raw_romaji_without_committing() {
        // D-13 used to say BackSpace in the commit display state commits first and
        // is then forwarded. D-160 (Phase 9) replaces that: it reverts to the
        // original romaji ("a" minus its last character) instead, committing
        // nothing.
        let mut ctx = SekkaContext::new();
        ctx.process_key('a', false);
        ctx.process_key('\0', true);
        assert!(ctx.poll_output().is_none());
        assert!(ctx.last_commit.is_some());

        let reverted = ctx.backspace();
        assert!(reverted);
        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.get_preedit(), "");
        assert!(ctx.last_commit.is_none());

        // The romaji is now exhausted, so a further BackSpace is unconsumed.
        assert!(!ctx.backspace());
        assert!(ctx.poll_output().is_none());
    }

    // === Invariants and transitions of the commit display state (VALIDATION.md Wave 0 Gaps 1 and 2) ===

    /// Shared helper dictionary for producing input with two or more candidates
    fn two_candidate_dictionary() -> MockDictionary {
        let mut dict = MockDictionary::new();
        dict.add_entry("か", "蚊");
        dict.add_entry("か", "火");
        dict
    }

    #[test]
    fn the_romaji_buffer_is_empty_in_the_commit_display_state() {
        // Through convert_and_stage (Ctrl-J).
        let mut ctx = SekkaContext::new();
        ctx.process_key('k', false);
        ctx.process_key('a', false);
        ctx.process_key('\0', true);
        assert!(ctx.last_commit.is_some());
        assert!(ctx.romaji_buffer.is_empty());

        // Through confirm (Selecting -> Enter).
        let mut ctx2 = SekkaContext::new();
        ctx2.add_dictionary(Arc::new(two_candidate_dictionary()));
        commit_then_reselect(&mut ctx2, "ka");
        assert_eq!(ctx2.state(), ConversionState::Selecting);
        ctx2.confirm();
        assert!(ctx2.last_commit.is_some());
        assert!(ctx2.romaji_buffer.is_empty());

        // Through cancel (Selecting -> Esc).
        let mut ctx3 = SekkaContext::new();
        ctx3.add_dictionary(Arc::new(two_candidate_dictionary()));
        commit_then_reselect(&mut ctx3, "ka");
        assert_eq!(ctx3.state(), ConversionState::Selecting);
        ctx3.cancel();
        assert!(ctx3.last_commit.is_some());
        assert!(ctx3.romaji_buffer.is_empty());
    }

    #[test]
    fn the_key_after_ctrl_j_commits_the_word() {
        let mut ctx = SekkaContext::new();
        ctx.process_key('k', false);
        ctx.process_key('a', false);
        ctx.process_key('\0', true);
        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.get_preedit(), "か");

        let consumed = ctx.process_key('d', false);
        assert!(consumed);
        assert_eq!(ctx.poll_output(), Some("か".to_string()));
        // The second poll_output is None (no double commit).
        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.get_preedit(), "d");
        assert!(ctx.last_commit.is_none());
    }

    #[test]
    fn committing_romaji_in_the_commit_display_state_returns_true_even_with_an_empty_buffer() {
        let mut ctx = SekkaContext::new();
        ctx.process_key('k', false);
        ctx.process_key('a', false);
        ctx.process_key('\0', true);
        assert!(ctx.poll_output().is_none());

        // Directly preventing a recurrence of Pitfall 1: it returns true even with an empty buffer.
        let committed = ctx.commit_raw_romaji();
        assert!(committed);
        assert_eq!(ctx.poll_output(), Some("か".to_string()));
    }

    #[test]
    fn backspace_returns_true_in_the_commit_display_state_even_with_an_empty_buffer() {
        let mut ctx = SekkaContext::new();
        ctx.process_key('k', false);
        ctx.process_key('a', false);
        ctx.process_key('\0', true);
        assert!(ctx.poll_output().is_none());

        // Pitfall 1 and D-160 (replaces D-13): it returns true even with an empty
        // romaji buffer, reverting to the original romaji ("ka" minus its last
        // character) instead of committing.
        let reverted = ctx.backspace();
        assert!(reverted);
        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.get_preedit(), "k");
    }

    #[test]
    fn backspace_does_not_commit_while_there_is_romaji() {
        let mut ctx = SekkaContext::new();
        ctx.process_key('k', false);
        ctx.process_key('a', false);

        let flushed = ctx.backspace();
        assert!(flushed);
        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.get_preedit(), "k");
    }

    #[test]
    fn repeated_backspace_after_conversion_empties_the_buffer_and_then_returns_false() {
        // D-160: once the reverted romaji itself has been fully deleted by
        // repeated BackSpace, the next BackSpace is unconsumed (an ordinary
        // BackSpace reaches the application from there).
        let mut ctx = SekkaContext::new();
        ctx.process_key('k', false);
        ctx.process_key('a', false);
        ctx.process_key('\0', true);
        assert!(ctx.poll_output().is_none());

        assert!(ctx.backspace());
        assert_eq!(ctx.get_preedit(), "k");
        assert!(ctx.poll_output().is_none());

        assert!(ctx.backspace());
        assert_eq!(ctx.get_preedit(), "");
        assert!(ctx.poll_output().is_none());

        assert!(!ctx.backspace());
        assert!(ctx.poll_output().is_none());
    }

    #[test]
    fn backspace_after_confirming_a_reselected_word_reverts_to_the_same_raw_romaji() {
        // D-160/D-161: confirming a different candidate during reselection
        // (`confirm`) carries over the original romaji from before reselection
        // began, so BackSpace afterward reverts to that same romaji, not to the
        // newly confirmed word's own (nonexistent) romaji.
        let mut dict = MockDictionary::new();
        dict.add_entry("かんじ", "漢字");
        dict.add_entry("かんじ", "幹事");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        // "Kanji" (capitalized) requests kanji-first ordering (D-07), so the Kanji
        // group leads and the first candidate is 漢字.
        let first = commit_then_reselect(&mut ctx, "Kanji");
        assert_eq!(first, "漢字");
        ctx.next_candidate();
        assert_eq!(
            ctx.get_candidates()[ctx.get_candidate_index() as usize].display,
            "幹事"
        );
        ctx.confirm();

        assert!(ctx.backspace());
        assert_eq!(ctx.get_preedit(), "Kanj");
        assert!(ctx.poll_output().is_none());

        ctx.process_key('i', false);
        let staged = ctx.process_key('\0', true);
        assert!(staged);
        assert_eq!(ctx.get_preedit(), "漢字");
    }

    #[test]
    fn backspace_after_cancelling_reselection_reverts_to_the_raw_romaji() {
        // D-160/D-161: cancelling reselection (Esc/q/Ctrl-G) puts the originally
        // committed word back into the commit display state without touching
        // last_commit, so BackSpace afterward still reverts to the same original
        // romaji.
        let mut dict = MockDictionary::new();
        dict.add_entry("かんじ", "漢字");
        dict.add_entry("かんじ", "幹事");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        commit_then_reselect(&mut ctx, "Kanji");
        ctx.next_candidate();
        ctx.cancel();
        assert_eq!(ctx.get_preedit(), "漢字");

        assert!(ctx.backspace());
        assert_eq!(ctx.get_preedit(), "Kanj");
        assert!(ctx.poll_output().is_none());
    }

    #[test]
    fn backspace_during_reselection_closes_the_window_and_reverts_to_the_raw_romaji() {
        // D-161: BackSpace during reselection closes the candidate window (the
        // same three resets as `cancel`) and reverts to the original romaji, like
        // D-160 does in the commit display state.
        let mut dict = MockDictionary::new();
        dict.add_entry("かんじ", "漢字");
        dict.add_entry("かんじ", "幹事");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        commit_then_reselect(&mut ctx, "Kanji");
        ctx.next_candidate();
        assert_eq!(ctx.state(), ConversionState::Selecting);

        assert!(ctx.backspace());
        assert_eq!(ctx.state(), ConversionState::Input);
        assert!(ctx.get_candidates().is_empty());
        assert_eq!(ctx.get_candidate_index(), -1);
        assert_eq!(ctx.get_preedit(), "Kanj");
        assert!(ctx.poll_output().is_none());
    }

    #[test]
    fn backspace_to_the_raw_romaji_records_no_learning() {
        // D-160: reverting to the romaji via BackSpace never calls
        // flush_last_commit, so the candidate that was on screen is never
        // recorded as learned. Part (2) below is the contrast: the same sequence
        // but flushing instead of backspacing does learn, confirming the harness
        // would actually catch it if BackSpace had learned too.
        let mut master = MockDictionary::new();
        master.add_entry("かんじ", "漢字");
        master.add_entry("かんじ", "幹事");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(master), user_dict.clone()]);

        // (1) Confirm 幹事 during reselection, then BackSpace to the romaji
        // instead of flushing: nothing is learned.
        commit_then_reselect(&mut ctx, "Kanji");
        ctx.next_candidate();
        ctx.confirm();
        assert!(ctx.backspace());
        ctx.process_key('i', false);
        ctx.process_key('\0', true);
        assert_eq!(
            ctx.get_preedit(),
            "漢字",
            "backspace-to-romaji must not record learning for 幹事"
        );
        ctx.reset();

        // (2) Contrast: the same sequence but flushing (instead of BackSpace-ing)
        // does learn, promoting 幹事 to the front of the Kanji-leading group (and
        // therefore to the overall first candidate, since "Kanji" is capitalized).
        commit_then_reselect(&mut ctx, "Kanji");
        ctx.next_candidate();
        ctx.confirm();
        assert!(ctx.flush_last_commit());
        ctx.poll_output();
        let recommitted = commit_then_reselect(&mut ctx, "Kanji");
        assert_eq!(
            recommitted, "幹事",
            "learning should have promoted 幹事 to first, unlike part (1)"
        );
    }

    #[test]
    fn staged_kana_switch_commits_nothing_and_records_no_learning() {
        // M008 (N3): restage_first_of in the commit display
        // state only change the staged candidate. Nothing is output at the
        // switch, and the flush that later commits the generated kana records
        // nothing (generated candidates carry no learn_pair), the same as
        // picking that candidate in the candidate window. Part (2) is the
        // contrast: flushing the dictionary candidate does learn, so the
        // lookup would catch a learning switch.
        let mut master = MockDictionary::new();
        master.add_entry("かんじ", "漢字");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(master), user_dict.clone()]);

        // (1) Switch to hiragana, then katakana, then flush: カンジ is
        // committed only at the flush, and nothing is learned.
        for ch in "Kanji".chars() {
            ctx.process_key(ch, false);
        }
        assert!(ctx.process_key('\0', true));
        assert_eq!(ctx.get_preedit(), "漢字");
        assert!(ctx.restage_first_of(&[CandidateKind::Hiragana]));
        assert_eq!(ctx.get_preedit(), "かんじ");
        assert!(ctx.poll_output().is_none(), "the switch must not commit");
        assert!(ctx.restage_first_of(&[CandidateKind::Katakana]));
        assert_eq!(ctx.get_preedit(), "カンジ");
        assert!(ctx.poll_output().is_none(), "the switch must not commit");
        assert_eq!(ctx.state(), ConversionState::Input);
        assert!(ctx.get_candidates().is_empty());
        assert!(ctx.flush_last_commit());
        assert_eq!(ctx.poll_output(), Some("カンジ".to_string()));
        assert!(
            user_dict
                .lookup("かんじ")
                .expect("lookup failed")
                .is_empty(),
            "the switched (generated) candidate must not be learned"
        );
        ctx.reset();

        // (2) Contrast: flushing the dictionary candidate does learn.
        for ch in "Kanji".chars() {
            ctx.process_key(ch, false);
        }
        assert!(ctx.process_key('\0', true));
        assert!(ctx.flush_last_commit());
        assert_eq!(ctx.poll_output(), Some("漢字".to_string()));
        assert!(
            !user_dict
                .lookup("かんじ")
                .expect("lookup failed")
                .is_empty(),
            "flushing the dictionary candidate should have been learned"
        );
    }

    #[test]
    fn commit_alt_passthrough_char_keeps_d12_learning_for_the_flushed_candidate() {
        // D-185 / D-12: an Alt-held printable key in the candidate window confirms
        // the selected candidate; the D-12 flush (`flush_last_commit`, the single
        // exit of learning, run by `dispatch_input` before the Alt branch) records
        // the selection and `commit_alt_passthrough_char` only appends the
        // character, so the learned candidate leads the next conversion.
        let mut master = MockDictionary::new();
        master.add_entry("かんじ", "漢字");
        master.add_entry("かんじ", "幹事");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(master), user_dict.clone()]);

        commit_then_reselect(&mut ctx, "Kanji");
        ctx.next_candidate();
        ctx.confirm();
        assert!(ctx.flush_last_commit());
        ctx.commit_alt_passthrough_char('d');
        assert_eq!(ctx.poll_output(), Some("幹事d".to_string()));
        assert!(ctx.poll_output().is_none());

        let recommitted = commit_then_reselect(&mut ctx, "Kanji");
        assert_eq!(
            recommitted, "幹事",
            "the candidate confirmed through the Alt path should have been learned"
        );
    }

    #[test]
    fn entering_reselection_causes_no_commit() {
        let mut ctx = SekkaContext::new();
        ctx.process_key('k', false);
        ctx.process_key('a', false);
        ctx.process_key('\0', true);
        assert!(ctx.poll_output().is_none());

        let entered = ctx.process_key('\0', true);
        assert!(entered);
        assert_eq!(ctx.state(), ConversionState::Selecting);
        assert!(ctx.poll_output().is_none());
        assert!(!ctx.get_candidates().is_empty());
    }

    #[test]
    fn confirming_a_reselection_only_returns_to_the_commit_display_state_without_committing() {
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(two_candidate_dictionary()));
        commit_then_reselect(&mut ctx, "ka");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        ctx.next_candidate();
        let second = ctx.get_preedit().to_string();
        ctx.confirm();
        assert_eq!(ctx.state(), ConversionState::Input);
        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.get_preedit(), second);
    }

    #[test]
    fn cancelling_returns_to_the_preedit_of_the_commit_display_state() {
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(two_candidate_dictionary()));
        let committed = commit_then_reselect(&mut ctx, "ka");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        ctx.next_candidate();
        ctx.cancel();
        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.get_preedit(), committed);
    }

    #[test]
    fn reselection_works_again_right_after_cancelling() {
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(two_candidate_dictionary()));
        commit_then_reselect(&mut ctx, "ka");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        ctx.cancel();
        assert_eq!(ctx.state(), ConversionState::Input);

        let entered = ctx.process_key('\0', true);
        assert!(entered);
        assert_eq!(ctx.state(), ConversionState::Selecting);
    }

    #[test]
    fn finalize_staged_commits_the_word_in_the_commit_display_state() {
        let mut ctx = SekkaContext::new();
        ctx.process_key('k', false);
        ctx.process_key('a', false);
        ctx.process_key('\0', true);
        assert!(ctx.poll_output().is_none());

        // We are not in the Selecting state, so confirm() does nothing and the staged word
        // is flushed as it is (D-15).
        ctx.finalize_staged();
        assert_eq!(ctx.poll_output(), Some("か".to_string()));
    }

    #[test]
    fn finalize_staged_during_reselection_commits_the_selected_candidate() {
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(two_candidate_dictionary()));
        commit_then_reselect(&mut ctx, "ka");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        ctx.next_candidate();
        let second = ctx.get_preedit().to_string();
        ctx.finalize_staged();
        assert_eq!(ctx.poll_output(), Some(second));
    }

    // === Learning wiring (D-32 to D-39; the tracer of Task 1) ===

    #[test]
    fn committing_a_symbol_puts_it_first_next_time() {
        // Tracer: typing 「@」 then Ctrl-J -> reselecting and confirming 「。」 -> committing on
        // the next key -> that word being recorded into the user dictionary -> typing 「@」 +
        // Ctrl-J again in the same session putting 「。」 first. It walks this single path
        // through all four layers: Candidate -> the Dictionary trait -> UserDict ->
        // SekkaContext (the recording point of D-34, the stable reordering of D-39, and the
        // provenance decision of D-32/D-33).
        let mut master = MockDictionary::new();
        master.add_entry("@", "．");
        master.add_entry("@", "・");
        master.add_entry("@", "。");
        master.add_entry("@", "…");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = UserDict::open(tmp.path().join("user_dict"))
            .expect("failed to open the user dictionary");
        // The same handle is used for the post-recording verification (avoiding a sled reopen).
        let user_dict = Arc::new(user_dict);

        let mut ctx = SekkaContext::new();
        // An order that fails unless the reordering of D-39 works: master first, user dictionary second.
        ctx.set_dictionaries(vec![Arc::new(master), user_dict.clone()]);

        // First round: commit "@", enter reselection and call next_candidate twice to select
        // 「。」 (the third entry of the candidate list).
        let committed = commit_then_reselect(&mut ctx, "@");
        assert_eq!(committed, "．");
        assert_eq!(ctx.state(), ConversionState::Selecting);

        ctx.next_candidate();
        ctx.next_candidate();
        assert_eq!(
            ctx.get_candidates()[ctx.get_candidate_index() as usize].display,
            "。"
        );

        ctx.confirm();
        assert!(ctx.poll_output().is_none());

        // D-34: a single call to flush_last_commit runs the recording.
        assert!(ctx.flush_last_commit());
        assert_eq!(ctx.poll_output(), Some("。".to_string()));

        // Second round: "@" + Ctrl-J again on the same context -> enter reselection and
        // confirm that the head of the display list from get_candidates() is 「。」
        // (convert_and_stage empties self.candidates right after staging, so seeing the
        // candidate list requires going as far as reselection, i.e. the second Ctrl-J).
        let recommitted = commit_then_reselect(&mut ctx, "@");
        assert_eq!(
            recommitted, "。",
            "the learned word should be staged in the preedit as the first candidate"
        );

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(
            displays.first(),
            Some(&"。"),
            "the learned word should come first: {:?}",
            displays
        );

        // UserDict::lookup("@") returns 「。」 with a last_selected of at least 1.
        let entries = user_dict.lookup("@").expect("lookup failed");
        assert!(
            entries
                .iter()
                .any(|e| e.word == "。" && e.last_selected >= 1),
            "UserDict::lookup(\"@\") should contain 「。」 with a last_selected of at least 1: {:?}",
            entries
        );
    }

    // === Pinning the two mechanisms of D-38 and the boundaries of D-32/D-33/D-35/D-37/D-39 (Task 2) ===

    // This section changes no production code and touches only `#[cfg(test)]`. The tracer of
    // Task 1 exercised just one mechanism, branch 6 (dictionary list order), so the other
    // mechanism D-38 decided to keep alongside it (branches 2 and 5, through
    // sort_candidates) and the boundaries of D-32/D-33/D-35/D-37 are each pinned by their
    // own independent test.

    /// Test dictionary that reports `mode() -> ReadWrite` but whose `record_selection`
    /// always returns `Err` (used to pin D-35; a minimal implementation that exists only to
    /// confirm a recording failure does not block the commit)
    struct AlwaysFailingDictionary {
        path: PathBuf,
    }

    impl AlwaysFailingDictionary {
        fn new() -> Self {
            AlwaysFailingDictionary {
                path: PathBuf::from("/tmp/always_failing_dict"),
            }
        }
    }

    impl Dictionary for AlwaysFailingDictionary {
        fn lookup(&self, _reading: &str) -> Result<Vec<DictEntry>, DictError> {
            Ok(Vec::new())
        }

        fn prefix_search(&self, _prefix: &str) -> Result<Vec<(String, Vec<DictEntry>)>, DictError> {
            Ok(Vec::new())
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn mode(&self) -> DictionaryMode {
            DictionaryMode::ReadWrite
        }

        fn record_selection(&self, _reading: &str, _word: &str) -> Result<(), DictError> {
            Err(DictError::ReadOnlyViolation)
        }
    }

    #[test]
    fn branches_2_and_5_let_learning_lead_within_a_group_through_sort_candidates_without_crossing_groups(
    ) {
        // The upper mechanism of D-38: through sort_candidates, which orders by group_rank
        // and then by descending last_selected (D-191). With all-lowercase input (branch 5) the Kanji
        // group comes last, so this simultaneously shows that learning changes only the
        // order inside the Kanji group and leaves the leading group (Hiragana) untouched
        // (preserving D-07).
        let mut master = MockDictionary::new();
        master.add_entry("かんじ", "漢字");
        master.add_entry("かんじ", "幹事");
        master.add_entry("かんじ", "監事");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(master), user_dict.clone()]);

        // First round: select and confirm 「幹事」, the second entry of the Kanji group.
        commit_then_reselect(&mut ctx, "kanji");
        assert!(
            ctx.select_kanji(),
            "it should be possible to switch directly to the first candidate of the Kanji kind"
        );
        assert_eq!(
            ctx.get_candidates()[ctx.get_candidate_index() as usize].display,
            "漢字"
        );
        ctx.next_candidate();
        assert_eq!(
            ctx.get_candidates()[ctx.get_candidate_index() as usize].display,
            "幹事"
        );
        ctx.confirm();
        assert!(ctx.poll_output().is_none());
        assert!(ctx.flush_last_commit());
        ctx.poll_output();

        // Second round: reconverting the same input puts 「幹事」 first inside the Kanji group.
        commit_then_reselect(&mut ctx, "kanji");
        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(
            displays[0], "かんじ",
            "the leading group stays Hiragana (preserving D-07): {:?}",
            displays
        );
        assert_eq!(
            displays[4], "幹事",
            "the learned word should come first inside the Kanji group: {:?}",
            displays
        );
        assert_eq!(displays.len(), 7);
    }

    #[test]
    fn branch_6_lets_learning_lead_through_the_dictionary_list_order_without_changing_the_candidate_set(
    ) {
        // The middle mechanism of D-38: the branch whose order is decided by the dictionary
        // list order (lookup_dictionary_exact plus the first-appearance order preserved by
        // merge_candidate) rather than by sort_candidates. It also shows that learning does
        // not change the number or the contents (the set) of the candidates.
        let mut master = MockDictionary::new();
        master.add_entry("@", "，");
        master.add_entry("@", "、");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(master), user_dict.clone()]);

        let committed = commit_then_reselect(&mut ctx, "@");
        assert_eq!(committed, "，");
        let before: Vec<String> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.clone())
            .collect();

        ctx.next_candidate();
        assert_eq!(
            ctx.get_candidates()[ctx.get_candidate_index() as usize].display,
            "、"
        );
        ctx.confirm();
        assert!(ctx.flush_last_commit());
        ctx.poll_output();

        let recommitted = commit_then_reselect(&mut ctx, "@");
        assert_eq!(recommitted, "、", "the learned word should come first");
        let after: Vec<String> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.clone())
            .collect();

        let mut before_sorted = before.clone();
        before_sorted.sort();
        let mut after_sorted = after.clone();
        after_sorted.sort();
        assert_eq!(
            before_sorted, after_sorted,
            "learning must not change the candidate set (count or contents): before={:?} after={:?}",
            before, after
        );
    }

    #[test]
    fn a_fuzzy_candidate_learned_under_another_reading_never_outranks_exact_matches() {
        // RANK-01 / D-144 / D-148: a fuzzy candidate learned under one reading
        // must never let a different reading's exact match fall behind it.
        // `MockDictionary` does not implement `symspell_bucket` (it keeps the
        // default, empty implementation), so before any learning happens the
        // only source of a SymSpell hit between あと and もと is the UserDict's
        // index built by `record_selection` (`もと` gets indexed only after it
        // is confirmed once). Before that, Ato never sees 基/元 as candidates.
        let mut master = MockDictionary::new();
        master.add_entry("あと", "後");
        master.add_entry("あと", "跡");
        master.add_entry("もと", "基");
        master.add_entry("もと", "元");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(master), user_dict.clone()]);

        // First round: learn 元 under the もと reading (RANK-02: exact match
        // learning is unaffected by D-144).
        let committed = commit_then_reselect(&mut ctx, "Moto");
        assert_eq!(committed, "基");
        ctx.next_candidate();
        assert_eq!(
            ctx.get_candidates()[ctx.get_candidate_index() as usize].display,
            "元"
        );
        ctx.confirm();
        assert!(ctx.poll_output().is_none());
        assert!(ctx.flush_last_commit());
        ctx.poll_output();

        // Second round: read Ato. The learned 元 must show up (not a fluke of
        // an empty candidate list) with tier 1 and last_selected >= 1, coming from
        // the UserDict's SymSpell index that record_selection just populated.
        let first = commit_then_reselect(&mut ctx, "Ato");
        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        let moto_candidate = ctx
            .get_candidates()
            .iter()
            .find(|c| c.display == "元")
            .unwrap_or_else(|| panic!("元 is missing from the Ato candidate list: {:?}", displays));
        assert_eq!(
            moto_candidate.tier, 1,
            "元 should be a SymSpell (tier 1) candidate for Ato: {:?}",
            displays
        );
        assert!(
            moto_candidate.last_selected >= 1,
            "元 should carry the learned last_selected: {:?}",
            displays
        );
        assert_eq!(
            first, "後",
            "an unlearned exact match (後) must not be outranked by a fuzzy candidate learned under another reading (RANK-01): {:?}",
            displays
        );
        assert_eq!(
            &displays[..4],
            &["後", "跡", "元", "基"],
            "the learned fuzzy candidate (元) should lead the fuzzy stage, behind every exact match (D-145): {:?}",
            displays
        );

        // reset() discards the read-only Ato conversion without learning it (D-06).
        ctx.reset();

        // Third round: Moto should still commit 元 first (RANK-02 unaffected).
        let recommitted = commit_then_reselect(&mut ctx, "Moto");
        assert_eq!(recommitted, "元");
    }

    #[test]
    fn learning_a_word_under_a_neighbouring_reading_does_not_lift_it_among_exact_matches() {
        // D-147 / RANK-02: recording a selection under one reading (かど) must not
        // let the fuzzy-stage last_selected it creates carry into a different reading's
        // (かく) exact match of the same word (角). `MockDictionary` has no
        // `symspell_bucket` of its own (same setup as
        // `a_fuzzy_candidate_learned_under_another_reading_never_outranks_exact_matches`
        // above), so before any learning happens the only source of a SymSpell hit
        // between かく and かど is the UserDict's index, which `record_selection`
        // builds only once かど has actually been confirmed. 門 (also under かど,
        // never selected) is the witness that the かど SymSpell bucket really is
        // feeding かく's fuzzy stage: if it is missing, the merge never crossed the
        // stage boundary D-147 guards, and the test would pass for the wrong reason.
        let mut master = MockDictionary::new();
        master.add_entry("かく", "核");
        master.add_entry("かく", "格");
        master.add_entry("かく", "角");
        master.add_entry("かど", "角");
        master.add_entry("かど", "門");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(master), user_dict.clone()]);

        // First round: learn 角 under the かど reading.
        let committed = commit_then_reselect(&mut ctx, "Kado");
        assert_eq!(committed, "角");
        ctx.confirm();
        assert!(ctx.poll_output().is_none());
        assert!(ctx.flush_last_commit());
        ctx.poll_output();

        // Second round: read かく. 角 there is an exact match, unlearned under かく
        // itself; its last_selected must stay 0 even though かど's SymSpell bucket now
        // really does feed かく's fuzzy stage (witnessed by 門, tier 1).
        let first = commit_then_reselect(&mut ctx, "Kaku");
        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        let mon_candidate = ctx.get_candidates().iter().find(|c| c.display == "門");
        assert_eq!(
            mon_candidate.map(|c| c.tier),
            Some(1),
            "門 (only reachable from かど) must appear as a tier-1 candidate for Kaku, proving the かど bucket fed かく: {:?}",
            displays
        );
        let kaku_matches: Vec<&Candidate> = ctx
            .get_candidates()
            .iter()
            .filter(|c| c.display == "角")
            .collect();
        assert_eq!(
            kaku_matches.len(),
            1,
            "角 must be deduplicated to a single candidate: {:?}",
            displays
        );
        assert_eq!(
            kaku_matches[0].tier, 0,
            "角 must stay an exact match (tier 0) for Kaku: {:?}",
            displays
        );
        assert_eq!(
            kaku_matches[0].last_selected, 0,
            "角 must not carry over the last_selected learned under かど (D-147, RANK-01): {:?}",
            displays
        );
        assert_eq!(
            first, "核",
            "an unlearned exact match (核) must not be outranked by 角's borrowed last_selected: {:?}",
            displays
        );
        assert_eq!(
            &displays[..4],
            &["核", "格", "角", "門"],
            "the exact matches must stay ahead of the fuzzy stage: {:?}",
            displays
        );

        // Learn 角 under its own reading (かく) too - same-stage learning (RANK-02)
        // must keep working after D-147.
        ctx.next_candidate();
        ctx.next_candidate();
        assert_eq!(
            ctx.get_candidates()[ctx.get_candidate_index() as usize].display,
            "角"
        );
        ctx.confirm();
        assert!(ctx.poll_output().is_none());
        assert!(ctx.flush_last_commit());
        ctx.poll_output();

        // Third round: かく's own learning must now take effect.
        let recommitted = commit_then_reselect(&mut ctx, "Kaku");
        assert_eq!(
            recommitted, "角",
            "learning under the matching reading (かく) must promote 角 (RANK-02)"
        );
    }

    #[test]
    fn okuri_ari_learning_records_the_raw_word_before_okurigana_is_appended_and_never_doubles_it() {
        // Row 1 of the D-33 table: pins that the raw word 「感」 held by learn_pair is recorded
        // rather than the display (「感じ」, after the okurigana was appended), and that
        // reconverting does not produce a doubled okurigana such as 「感じじ」.
        let mut master = MockDictionary::new();
        master.add_entry("かんj", "感");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(master), user_dict.clone()]);

        let committed = commit_then_reselect(&mut ctx, "kanJi");
        assert_eq!(committed, "感じ");
        ctx.confirm();
        assert!(ctx.flush_last_commit());
        ctx.poll_output();

        let entries = user_dict.lookup("かんj").expect("lookup failed");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].word, "感",
            "the recorded word should be the raw word before the okurigana was appended (D-33)"
        );
        assert!(entries[0].last_selected >= 1);

        // Reconverting the same input does not produce a word with doubled okurigana.
        let recommitted = commit_then_reselect(&mut ctx, "kanJi");
        assert_eq!(recommitted, "感じ");
        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert!(
            !displays.iter().any(|d| d.contains("感じじ")),
            "a word with doubled okurigana crept in: {:?}",
            displays
        );
    }

    #[test]
    fn learning_in_branch_4_records_the_raw_word_before_substitution_and_leaves_no_garbage() {
        // Row 2 of the D-33 table: pins that the raw word 「#3年」 held by learn_pair is
        // recorded rather than the display (「二千二十三年」, after the # substitution), and that
        // converting the next digit run (2024nen) with the recorded word still yields a
        // candidate whose # substitution succeeded (leftover garbage would make the
        // substitution fail and drop the candidate).
        let mut master = MockDictionary::new();
        master.add_entry("#ねん", "#3年");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(master), user_dict.clone()]);

        let committed = commit_then_reselect(&mut ctx, "2023nen");
        assert_eq!(committed, "二千二十三年");
        ctx.confirm();
        assert!(ctx.flush_last_commit());
        ctx.poll_output();

        let entries = user_dict.lookup("#ねん").expect("lookup failed");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].word, "#3年",
            "the recorded word should be the raw word before the # substitution (D-33)"
        );
        assert!(
            !entries.iter().any(|e| e.word == "二千二十三年"),
            "the display string with the # already substituted must not be recorded: {:?}",
            entries
        );

        // Converting 2024nen next yields a candidate whose # substitution succeeded.
        commit_then_reselect(&mut ctx, "2024nen");
        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert!(
            displays.contains(&"二千二十四年"),
            "a candidate with a successful # substitution should appear (leftover garbage would make the substitution fail and drop it): {:?}",
            displays
        );
    }

    #[test]
    fn generated_candidates_are_not_recorded() {
        // D-32: committing and flushing a generated candidate that consulted no dictionary
        // at all (here the hiragana fallback) leaves the user dictionary empty.
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![user_dict.clone()]);

        let committed = commit_then_reselect(&mut ctx, "Kanji");
        assert_eq!(
            committed, "かんじ",
            "with no dictionary the generated hiragana candidate should be first"
        );
        ctx.confirm();
        assert!(ctx.flush_last_commit());

        let results = user_dict.prefix_search("").expect("prefix_search failed");
        assert!(
            results.is_empty(),
            "generated candidates must not be recorded into the user dictionary (D-32): {:?}",
            results
        );
    }

    #[test]
    fn candidates_from_the_digits_only_branch_are_not_recorded() {
        // D-32/Pitfall 1: the 4 candidates of branch 3 (digits only) are classified as
        // CandidateKind::Kanji, but no dictionary was consulted at all, so learn_pair stays
        // None. The single case that fails only "an implementation that decides provenance
        // from the candidate kind".
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![user_dict.clone()]);

        let committed = commit_then_reselect(&mut ctx, "2023");
        assert_eq!(committed, "２０２３");
        ctx.confirm();
        assert!(ctx.flush_last_commit());

        let results = user_dict.prefix_search("").expect("prefix_search failed");
        assert!(
            results.is_empty(),
            "candidates of branch 3 (digits only) consulted no dictionary and must not be recorded (D-32): {:?}",
            results
        );
    }

    #[test]
    fn committing_succeeds_with_zero_writable_dictionaries() {
        // D-37: even committing with only the ReadOnly master dictionary passed to
        // set_dictionaries (zero writable dictionaries), flush_last_commit returns true and
        // the commit always succeeds.
        let mut master = MockDictionary::new();
        master.add_entry("かんじ", "漢字");

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(master)]);

        commit_then_reselect(&mut ctx, "kanji");
        ctx.confirm();
        assert!(ctx.poll_output().is_none());

        assert!(
            ctx.flush_last_commit(),
            "the flush should succeed even with zero writable dictionaries (D-37)"
        );
        assert!(ctx.poll_output().is_some());
    }

    #[test]
    fn only_the_first_writable_dictionary_records_and_a_recording_failure_still_commits() {
        // (a) D-37: with several writable dictionaries, only the first one is recorded into.
        let mut master = MockDictionary::new();
        master.add_entry("かんじ", "漢字");
        let tmp1 = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict1 = Arc::new(
            UserDict::open(tmp1.path().join("user_dict1"))
                .expect("failed to open the user dictionary"),
        );
        let tmp2 = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict2 = Arc::new(
            UserDict::open(tmp2.path().join("user_dict2"))
                .expect("failed to open the user dictionary"),
        );

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![
            Arc::new(master),
            user_dict1.clone(),
            user_dict2.clone(),
        ]);

        commit_then_reselect(&mut ctx, "kanji");
        assert!(ctx.select_kanji());
        ctx.confirm();
        assert!(ctx.flush_last_commit());

        let entries1 = user_dict1.lookup("かんじ").expect("lookup failed");
        assert_eq!(
            entries1.len(),
            1,
            "only the first ReadWrite dictionary should be recorded into (D-37)"
        );
        assert_eq!(entries1[0].word, "漢字");

        let entries2 = user_dict2.lookup("かんじ").expect("lookup failed");
        assert!(
            entries2.is_empty(),
            "the second ReadWrite dictionary should not be recorded into (D-37): {:?}",
            entries2
        );

        // (b) D-35: even when record_selection of the first ReadWrite dictionary returns Err,
        // the commit always succeeds.
        let mut ctx2 = SekkaContext::new();
        let mut master2 = MockDictionary::new();
        master2.add_entry("かんじ", "漢字");
        ctx2.set_dictionaries(vec![
            Arc::new(AlwaysFailingDictionary::new()),
            Arc::new(master2),
        ]);

        commit_then_reselect(&mut ctx2, "kanji");
        assert!(ctx2.select_kanji());
        ctx2.confirm();
        assert!(
            ctx2.flush_last_commit(),
            "the flush should succeed even when record_selection returns Err (D-35)"
        );
        assert!(ctx2.poll_output().is_some());
    }

    #[test]
    fn set_dictionaries_stably_moves_readwrite_dictionaries_first_keeping_relative_order() {
        // D-39: even passing three dictionaries as ReadOnly -> ReadWrite -> ReadOnly, the
        // ReadWrite one moves to the front while the relative order of the two ReadOnly ones
        // stays as passed (a stable sort). Both are observed at once in the candidate display
        // list of branch 6.
        let mut master1 = MockDictionary::new();
        master1.add_entry("@", "one");
        let mut master2 = MockDictionary::new();
        master2.add_entry("@", "two");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = UserDict::open(tmp.path().join("user_dict"))
            .expect("failed to open the user dictionary");
        user_dict
            .record_selection("@", "user_word")
            .expect("failed to record the selection");

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![
            Arc::new(master1),
            Arc::new(user_dict),
            Arc::new(master2),
        ]);

        let committed = commit_then_reselect(&mut ctx, "@");
        assert_eq!(
            committed, "user_word",
            "the ReadWrite dictionary should have been reordered to the front (D-39)"
        );

        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(displays[0], "user_word");
        let pos_one = displays
            .iter()
            .position(|d| *d == "one")
            .expect("one not found");
        let pos_two = displays
            .iter()
            .position(|d| *d == "two")
            .expect("two not found");
        assert!(
            pos_one < pos_two,
            "the relative order of the two ReadOnly dictionaries stays as passed (D-39): {:?}",
            displays
        );
    }

    // === D-102: save_dictionaries ===

    #[test]
    fn save_dictionaries_returns_ok_without_dictionaries() {
        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![]);
        assert!(ctx.save_dictionaries().is_ok());
    }

    #[test]
    fn save_dictionaries_calls_save_on_every_dictionary() {
        let dict1 = Arc::new(MockDictionary::new());
        let dict2 = Arc::new(MockDictionary::new());

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![dict1.clone(), dict2.clone()]);

        assert!(ctx.save_dictionaries().is_ok());
        assert_eq!(dict1.save_call_count(), 1);
        assert_eq!(dict2.save_call_count(), 1);
    }

    #[test]
    fn save_dictionaries_returns_the_first_error_while_still_trying_the_rest() {
        let dict1 = Arc::new(MockDictionary::new().with_save_failure());
        let dict2 = Arc::new(MockDictionary::new());

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![dict1.clone(), dict2.clone()]);

        assert!(ctx.save_dictionaries().is_err());
        assert_eq!(dict1.save_call_count(), 1);
        assert_eq!(
            dict2.save_call_count(),
            1,
            "the save of the second should still be attempted even when the first fails"
        );
    }

    // === Word registration (Phase 10) ===

    /// D-168: the typed reading ("せっかい", what the user actually typed) is
    /// what registration captures, not `Candidate.reading` (the dictionary
    /// headword, "せっか") - even when the staged candidate came from a
    /// SymSpell path-2 fuzzy match (a delete variant of the typed reading is
    /// itself a dictionary key).
    #[test]
    fn registration_entry_captures_the_typed_reading_not_the_candidate_reading() {
        let mut dict = MockDictionary::new();
        dict.add_entry("せっか", "赤化");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        for ch in "Sekkai".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert_eq!(
            ctx.get_preedit(),
            "赤化",
            "SymSpell path 2 should stage 赤化 for a typo of せっか - if this \
             assumption broke, stop here and report rather than weaken the \
             expectation"
        );

        assert!(
            ctx.begin_registration(),
            "begin_registration should succeed with a staged candidate"
        );
        assert_eq!(ctx.registration_reading(), Some("せっかい"));
        assert_eq!(ctx.registration_prompt(), Some("登録 ".to_string()));
        assert_eq!(ctx.registration_word(), Some(String::new()));
    }

    /// REG-02 / D-172 / D-35: inner commits during registration never reach
    /// the application (outer `get_preedit()`/`poll_output()`) - they are
    /// absorbed into the word being assembled, and only the outermost step's
    /// Enter finally commits. Also confirms `finish_registration` succeeds
    /// even when no `ReadWrite` dictionary is set (D-35: a recording failure
    /// - or here, nothing to record into - never blocks the commit).
    #[test]
    fn registration_inner_isolation_keeps_inner_commits_out_of_the_application() {
        let mut dict = MockDictionary::new();
        dict.add_entry("せっか", "赤化");
        dict.add_entry("せき", "石");
        dict.add_entry("か", "火");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        for ch in "Sekka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert_eq!(ctx.get_preedit(), "赤化");

        assert!(ctx.begin_registration());

        for ch in "Seki".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.active_mut().process_key('\0', true);
        ctx.absorb_registration_output();

        ctx.active_mut().process_key('K', false);
        ctx.absorb_registration_output();

        assert_eq!(
            ctx.poll_output(),
            None,
            "nothing should reach the application while registering"
        );
        assert_eq!(ctx.registration_word(), Some("石K".to_string()));
        assert_eq!(
            ctx.get_preedit(),
            "赤化",
            "the outer context's own preedit stays frozen at the moment Ctrl-R was pressed"
        );

        ctx.active_mut().process_key('a', false);
        ctx.active_mut().process_key('\0', true);
        ctx.absorb_registration_output();
        assert_eq!(ctx.registration_word(), Some("石火".to_string()));

        assert!(
            ctx.finish_registration(),
            "finish_registration should succeed even with no ReadWrite dictionary set"
        );
        assert_eq!(ctx.poll_output(), Some("石火".to_string()));
        assert!(!ctx.is_registering());
        assert_eq!(ctx.get_preedit(), "");
    }

    /// Types `outer`, converts it with Ctrl-J, presses Ctrl-R, then types each
    /// string of `inner_steps` into the innermost step and (except the last,
    /// when `convert_last_step` is false - the D-176 raw-romaji path) converts
    /// it with Ctrl-J too, calling `absorb_registration_output` after every
    /// key, exactly the sequence capi drives (one absorb per key event). Finally
    /// calls `finish_registration` and returns `poll_output()`.
    fn register_word(
        ctx: &mut SekkaContext,
        outer: &str,
        inner_steps: &[&str],
        convert_last_step: bool,
    ) -> Option<String> {
        for ch in outer.chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert!(
            ctx.begin_registration(),
            "begin_registration should succeed with a staged candidate"
        );

        let last_index = inner_steps.len().saturating_sub(1);
        for (i, step) in inner_steps.iter().enumerate() {
            for ch in step.chars() {
                ctx.active_mut().process_key(ch, false);
                ctx.absorb_registration_output();
            }
            if !step.is_empty() && (i != last_index || convert_last_step) {
                ctx.active_mut().process_key('\0', true);
                ctx.absorb_registration_output();
            }
        }

        ctx.finish_registration();
        ctx.poll_output()
    }

    /// REG-07 / D-194: a word registered under a reading takes over the head
    /// of that reading's user-dictionary entries even when another word was
    /// already learned there (the registration is recorded last, so it carries
    /// the highest sequence number).
    #[test]
    fn finish_registration_puts_the_word_first_even_over_a_learned_word() {
        let mut dict = MockDictionary::new();
        dict.add_entry("せっか", "赤化");
        dict.add_entry("せき", "石");
        dict.add_entry("か", "火");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );
        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(dict), user_dict.clone()]);

        // Learn 赤化 twice through ordinary flush (D-34).
        for _ in 0..2 {
            for ch in "Sekka".chars() {
                ctx.process_key(ch, false);
            }
            ctx.process_key('\0', true);
            ctx.flush_last_commit();
            ctx.poll_output();
        }

        let word = register_word(&mut ctx, "Sekka", &["Seki", "Ka"], true);
        assert_eq!(word, Some("石火".to_string()));

        let entries = user_dict.lookup("せっか").expect("lookup failed");
        assert_eq!(entries.len(), 2, "{:?}", entries);
        assert_eq!(entries[0].word, "石火");
        assert_eq!(entries[1].word, "赤化");
        assert!(
            entries[0].last_selected > entries[1].last_selected,
            "the registration is the last record, so 石火 must carry a higher number than 赤化: {:?}",
            entries
        );

        for ch in "Sekka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert_eq!(ctx.get_preedit(), "石火");
    }

    /// D-183: registration does not change D-07's group order (kana readings
    /// before dictionary words) - an all-lowercase query still lists the four
    /// D-07 kana/alphabet candidates first, with the dictionary word group
    /// (headed by the just-registered word) starting right after.
    #[test]
    fn finish_registration_heads_the_dictionary_group_for_lowercase_input() {
        let mut dict = MockDictionary::new();
        dict.add_entry("せっか", "赤化");
        dict.add_entry("せき", "石");
        dict.add_entry("か", "火");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );
        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(dict), user_dict.clone()]);

        for _ in 0..2 {
            for ch in "Sekka".chars() {
                ctx.process_key(ch, false);
            }
            ctx.process_key('\0', true);
            ctx.flush_last_commit();
            ctx.poll_output();
        }
        let word = register_word(&mut ctx, "Sekka", &["Seki", "Ka"], true);
        assert_eq!(word, Some("石火".to_string()));

        commit_then_reselect(&mut ctx, "sekka");
        let candidates = ctx.get_candidates();
        let display: Vec<&str> = candidates.iter().map(|c| c.display.as_str()).collect();
        assert_eq!(
            &display[0..4],
            &["せっか", "セッカ", "ｓｅｋｋａ", "sekka"],
            "実測: {:?}",
            display
        );
        let ishibi_pos = display
            .iter()
            .position(|d| *d == "石火")
            .expect("石火 should be a candidate");
        assert_eq!(ishibi_pos, 4, "実測: {:?}", display);
        let akabi_pos = display
            .iter()
            .position(|d| *d == "赤化")
            .expect("赤化 should be a candidate");
        assert!(
            akabi_pos > ishibi_pos,
            "赤化 should sit behind 石火: {:?}",
            display
        );
    }

    /// D-179 / D-181's prerequisite: the candidate that was staged in the
    /// commit display state right before Ctrl-R is neither committed nor
    /// learned once registration finishes.
    #[test]
    fn finish_registration_records_nothing_for_the_candidate_staged_before_ctrl_r() {
        let mut dict = MockDictionary::new();
        dict.add_entry("せっか", "赤化");
        dict.add_entry("せき", "石");
        dict.add_entry("か", "火");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );
        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(dict), user_dict.clone()]);

        let word = register_word(&mut ctx, "Sekka", &["Seki", "Ka"], true);
        assert_eq!(word, Some("石火".to_string()));

        let entries = user_dict.lookup("せっか").expect("lookup failed");
        assert_eq!(
            entries.len(),
            1,
            "赤化 (the candidate staged before Ctrl-R) must not appear: {:?}",
            entries
        );
        assert_eq!(entries[0].word, "石火");
        // The inner commits (石 and 火) take their numbers first, the
        // registration is recorded after them (Pitfall 2), so it is higher
        // than both.
        for inner_reading in ["せき", "か"] {
            for inner in user_dict.lookup(inner_reading).expect("lookup failed") {
                assert!(
                    entries[0].last_selected > inner.last_selected,
                    "the registration of 石火 must be numbered after the inner commit {:?} of {}: {:?}",
                    inner,
                    inner_reading,
                    entries
                );
            }
        }
    }

    /// REG-08: a word registered under a reading is found through the same
    /// fuzzy search (SymSpell) that finds any other user-dictionary entry -
    /// in the same process, with no restart in between.
    #[test]
    fn registration_fuzzy_search_finds_the_registered_word_from_a_typo() {
        let dict = MockDictionary::new();
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );
        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(dict), user_dict.clone()]);

        // D-176: the inner step is left as unconverted romaji (no trailing
        // Ctrl-J), exercising commit_raw_romaji's "commit as-is" path.
        let word = register_word(&mut ctx, "Rinakkusu", &["Linux"], false);
        assert_eq!(word, Some("Linux".to_string()));

        commit_then_reselect(&mut ctx, "Rinakusu");
        let candidates = ctx.get_candidates();
        assert!(
            candidates.iter().any(|c| c.display == "Linux"),
            "実測: {:?}",
            candidates.iter().map(|c| &c.display).collect::<Vec<_>>()
        );
    }

    // === Word registration entry / cancel (D-167/D-169/D-174/D-179/REG-04/REG-05, Phase 10) ===

    /// D-169: `begin_registration` refuses `NumberOnly`, `NumberPrefixed`
    /// and `Symbol` input, and input whose reading still contains ASCII (the
    /// converter could not turn all of it into kana, e.g. `Kanj` -> 「かんj」,
    /// which has the same headword shape as SKK-JISYO.L's okuri-ari convention
    /// keys, or the okurigana of `KanJ` -> 「j」). Refusing is a no-op: the
    /// staged candidate, the preedit and the state are unchanged, and
    /// nothing is committed.
    #[test]
    fn registration_entry_is_refused_for_numbers_symbols_and_ascii_readings() {
        for input in ["123", "2023nen", ".", "Kanj", "KanJ"] {
            let mut ctx = SekkaContext::new();
            for ch in input.chars() {
                ctx.process_key(ch, false);
            }
            let staged = ctx.process_key('\0', true);
            assert!(staged, "input={input}");
            let preedit = ctx.get_preedit().to_string();
            assert!(!preedit.is_empty(), "input={input}");
            assert!(ctx.has_staged_candidate(), "input={input}");

            assert!(!ctx.begin_registration(), "input={input} should be refused");
            assert!(!ctx.is_registering(), "input={input}");
            assert_eq!(ctx.get_preedit(), preedit, "input={input}");
            assert!(ctx.has_staged_candidate(), "input={input}");
            assert!(ctx.poll_output().is_none(), "input={input}");
        }

        // A number: the refusal is also a no-op from inside the candidate
        // window (D-167 - Ctrl-R is also accepted from Selecting, and a
        // refused shape there must not move the state either).
        let mut ctx = SekkaContext::new();
        for ch in "123".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        ctx.process_key('\0', true);
        assert_eq!(ctx.state(), ConversionState::Selecting);
        assert!(!ctx.begin_registration());
        assert_eq!(ctx.state(), ConversionState::Selecting);
    }

    /// #5: okuri-ari input (`KegaSu`, `kanJi`, an okurigana of several kana)
    /// starts a registration whose reading shows the stem and the okurigana
    /// joined by `*`, as libskk shows it.
    #[test]
    fn registration_entry_accepts_okuri_ari_input_and_shows_the_okurigana_boundary() {
        for (input, shown) in [
            ("KegaSu", "けが*す"),
            ("kanJi", "かん*じ"),
            ("ShiraBeru", "しら*べる"),
            ("KaTta", "か*った"),
            ("NesSuru", "ねっ*する"),
            ("NeSsuru", "ね*っする"),
        ] {
            let mut ctx = SekkaContext::new();
            for ch in input.chars() {
                ctx.process_key(ch, false);
            }
            ctx.process_key('\0', true);
            assert!(ctx.begin_registration(), "input={input}");
            assert_eq!(ctx.registration_reading(), Some(shown), "input={input}");
        }
    }

    /// #5 (ruling 2A2): the longest leading part of the okurigana a word ends
    /// with is removed, and nothing else - a word ending in other kana of the
    /// same row keeps them.
    #[test]
    fn strip_okurigana_removes_the_longest_leading_part_of_the_okurigana() {
        for (word, okurigana, stem) in [
            ("解", "る", "解"),
            ("解る", "る", "解"),
            ("解り", "る", "解り"),
            ("る", "る", ""),
            ("調べる", "べる", "調"),
            ("調べ", "べる", "調"),
            ("勝った", "った", "勝"),
            ("勝っ", "った", "勝"),
            ("感じ", "じ", "感"),
            ("途切れ", "る", "途切れ"),
        ] {
            assert_eq!(
                strip_okurigana(word, okurigana),
                stem,
                "word={word} okurigana={okurigana}"
            );
        }
    }

    /// A context with `dict` and a fresh user dictionary, for the okuri-ari
    /// registration tests (#5)
    fn context_with_user_dict(
        dict: MockDictionary,
    ) -> (SekkaContext, Arc<UserDict>, tempfile::TempDir) {
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );
        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(dict), user_dict.clone()]);
        (ctx, user_dict, tmp)
    }

    /// #5: a word registered on okuri-ari input is recorded stem only under
    /// the okuri-ari key (「けがs」), the stem plus the typed okurigana is
    /// committed, and every conjugation on the same consonant then converts
    /// to it first.
    #[test]
    fn okuri_ari_registration_records_the_stem_under_the_okuri_ari_key() {
        let mut dict = MockDictionary::new();
        dict.add_entry("え", "穢");
        let (mut ctx, user_dict, _tmp) = context_with_user_dict(dict);

        let word = register_word(&mut ctx, "KegaSu", &["E"], true);
        assert_eq!(word, Some("穢す".to_string()));

        let entries = user_dict.lookup("けがs").expect("lookup failed");
        assert_eq!(entries.len(), 1, "{:?}", entries);
        assert_eq!(entries[0].word, "穢");

        for (input, expected) in [("KegaSu", "穢す"), ("KegaSi", "穢し"), ("KegaSe", "穢せ")]
        {
            for ch in input.chars() {
                ctx.process_key(ch, false);
            }
            ctx.process_key('\0', true);
            assert_eq!(ctx.get_preedit(), expected, "input={input}");
            ctx.flush_last_commit();
            ctx.poll_output();
        }
    }

    /// #5 (ruling 2A2): a word assembled with the okurigana, or with its
    /// leading part, is recorded without it; a conjugated form that does not
    /// end with a leading part of the okurigana is recorded as it is.
    #[test]
    fn okuri_ari_registration_removes_the_okurigana_the_word_ends_with() {
        let mut dict = MockDictionary::new();
        dict.add_entry("けがす", "穢す");
        dict.add_entry("しらべ", "調べ");
        dict.add_entry("わかり", "解り");
        let (mut ctx, user_dict, _tmp) = context_with_user_dict(dict);

        let word = register_word(&mut ctx, "KegaSu", &["Kegasu"], true);
        assert_eq!(word, Some("穢す".to_string()));
        let entries = user_dict.lookup("けがs").expect("lookup failed");
        assert_eq!(entries[0].word, "穢");

        let word = register_word(&mut ctx, "ShiraBeru", &["Shirabe"], true);
        assert_eq!(word, Some("調べる".to_string()));
        let entries = user_dict.lookup("しらb").expect("lookup failed");
        assert_eq!(entries[0].word, "調");

        let word = register_word(&mut ctx, "WakaRu", &["Wakari"], true);
        assert_eq!(word, Some("解りる".to_string()));
        let entries = user_dict.lookup("わかr").expect("lookup failed");
        assert_eq!(entries[0].word, "解り");
    }

    /// #5: a word that is nothing but the okurigana leaves nothing to record,
    /// so Enter is refused like an empty word (REG-05) and the registration
    /// stays; an explicit reset during it commits the plain kana of what was
    /// typed, without the `*`.
    #[test]
    fn okuri_ari_registration_of_only_the_okurigana_is_refused() {
        let (mut ctx, user_dict, _tmp) = context_with_user_dict(MockDictionary::new());

        for ch in "KegaSu".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert!(ctx.begin_registration());
        for ch in "su".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.active_mut().process_key('\0', true);
        ctx.absorb_registration_output();

        assert!(!ctx.finish_registration());
        assert!(ctx.is_registering());
        assert!(ctx.poll_output().is_none());
        assert!(user_dict.lookup("けがs").expect("lookup failed").is_empty());

        ctx.finalize_for_reset();
        assert!(!ctx.is_registering());
        assert_eq!(ctx.poll_output(), Some("けがす".to_string()));
    }

    /// D-169: `begin_registration` accepts okuri-nashi `CaseBased` input
    /// (leading uppercase, `Kaku`) and all-lowercase `HiraganaConvertible`
    /// input (`kaku`), and the reading it captures is the plain kana of what
    /// was typed.
    #[test]
    fn registration_entry_accepts_okuri_nashi_case_based_and_lowercase_input() {
        let mut ctx = SekkaContext::new();
        for ch in "Kaku".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert!(ctx.begin_registration());
        assert_eq!(ctx.registration_reading(), Some("かく"));

        let mut ctx = SekkaContext::new();
        for ch in "kaku".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert!(ctx.begin_registration());
        assert_eq!(ctx.registration_reading(), Some("かく"));

        let mut ctx = SekkaContext::new();
        for ch in "Sekka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert!(ctx.begin_registration());
        assert_eq!(ctx.registration_reading(), Some("せっか"));
    }

    /// D-179 / REG-04: cancelling registration from the commit display state
    /// (no candidate window open) restores exactly the state right before
    /// Ctrl-R was pressed - the same staged candidate, still committable and
    /// still reselectable - and neither the candidate staged before Ctrl-R
    /// nor the inner step's own commit is ever learned.
    #[test]
    fn cancel_registration_restores_the_commit_display_exactly() {
        let mut dict = MockDictionary::new();
        dict.add_entry("せっか", "赤化");
        dict.add_entry("せき", "石");
        dict.add_entry("か", "火");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );
        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(dict), user_dict.clone()]);

        for ch in "Sekka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert_eq!(ctx.get_preedit(), "赤化");

        assert!(ctx.begin_registration());
        for ch in "Seki".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.active_mut().process_key('\0', true);
        ctx.absorb_registration_output();

        assert!(ctx.cancel_registration());

        assert!(!ctx.is_registering());
        assert_eq!(ctx.get_preedit(), "赤化");
        assert!(ctx.has_staged_candidate());
        assert_eq!(ctx.state(), ConversionState::Input);
        assert!(ctx.poll_output().is_none());

        assert!(
            user_dict.lookup("せき").expect("lookup failed").is_empty(),
            "the cancelled inner step's staged candidate (石) must not be learned"
        );
        assert!(
            user_dict
                .lookup("せっか")
                .expect("lookup failed")
                .is_empty(),
            "the candidate staged before Ctrl-R (赤化) must not be learned either"
        );

        // The outer step still works normally: the same staged candidate
        // can be committed as if Ctrl-R had never been pressed.
        assert!(ctx.flush_last_commit());
        assert_eq!(ctx.poll_output(), Some("赤化".to_string()));
    }

    /// D-167 / D-179: cancelling registration entered from inside the
    /// candidate window (a second Ctrl-J's reselection, D-08改) restores the
    /// same window with the same selected index and the same candidate
    /// list - not the original first candidate.
    #[test]
    fn cancel_registration_restores_the_selection_window_exactly() {
        let mut dict = MockDictionary::new();
        dict.add_entry("せき", "石");
        dict.add_entry("せき", "席");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        commit_then_reselect(&mut ctx, "Seki");
        ctx.next_candidate();
        assert_eq!(ctx.get_candidate_index(), 1);
        assert_eq!(ctx.get_preedit(), "席");
        let expected_display: Vec<String> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.clone())
            .collect();

        assert!(ctx.begin_registration());
        assert_eq!(ctx.registration_reading(), Some("せき"));

        for ch in "Ka".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.absorb_registration_output();

        assert!(ctx.cancel_registration());

        assert_eq!(ctx.state(), ConversionState::Selecting);
        assert_eq!(ctx.get_candidate_index(), 1);
        assert_eq!(ctx.get_preedit(), "席");
        let actual_display: Vec<String> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.clone())
            .collect();
        assert_eq!(actual_display, expected_display);
    }

    /// REG-05: an Enter with an empty word (nothing was ever typed into the
    /// registration step) is consumed but changes nothing - registration
    /// mode is left in place, nothing is committed and `registration_word`
    /// stays the empty string.
    #[test]
    fn empty_draft_enter_changes_nothing() {
        let mut ctx = SekkaContext::new();
        for ch in "Sekka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert!(ctx.begin_registration());

        assert!(!ctx.finish_registration());
        assert!(ctx.is_registering());
        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.registration_word(), Some(String::new()));
    }

    // === D-171 unbounded-recursion worked example (Phase 10, 10-03) ===

    /// D-171's own worked example: せき -> 石 is registered first, nested
    /// inside registering せっか -> 石火 - the exact keystroke sequence from
    /// CONTEXT.md (`S e k k a C-j C-r S e k i C-j C-r I s h i C-j Enter K a
    /// C-j Enter`). `Seki`/`Ishi` are `CaseBased` input, so the dictionary
    /// group (rank 0 for uppercase, `group_rank`) outranks hiragana - typing
    /// `Ishi` inside the nested step stages 石 (from the いし -> 石 entry),
    /// not the hiragana いし.
    #[test]
    fn nested_registration_registers_the_inner_word_into_the_outer_word() {
        let mut dict = MockDictionary::new();
        dict.add_entry("せっか", "赤化");
        dict.add_entry("せき", "石");
        dict.add_entry("か", "火");
        dict.add_entry("いし", "石");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );
        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(dict), user_dict.clone()]);

        for ch in "Sekka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert!(ctx.begin_registration());

        for ch in "Seki".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.active_mut().process_key('\0', true);
        ctx.absorb_registration_output();

        assert!(
            ctx.active_mut().begin_registration(),
            "entering a second level of registration"
        );
        assert_eq!(ctx.registration_reading(), Some("せっか"));
        assert_eq!(ctx.registration_prompt(), Some("せき 登録 ".to_string()));
        assert_eq!(ctx.registration_word(), Some(String::new()));

        for ch in "Ishi".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.active_mut().process_key('\0', true);
        ctx.absorb_registration_output();
        assert_eq!(ctx.registration_word(), Some("石".to_string()));

        assert!(ctx.finish_registration());
        ctx.absorb_registration_output();
        assert!(ctx.is_registering(), "the outer step should remain");
        assert_eq!(ctx.registration_prompt(), Some("登録 ".to_string()));
        assert_eq!(ctx.registration_word(), Some("石".to_string()));
        assert!(ctx.poll_output().is_none());

        for ch in "Ka".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.active_mut().process_key('\0', true);
        ctx.absorb_registration_output();
        assert_eq!(ctx.registration_word(), Some("石火".to_string()));

        assert!(ctx.finish_registration());
        ctx.absorb_registration_output();
        assert_eq!(ctx.poll_output(), Some("石火".to_string()));
        assert!(!ctx.is_registering());

        let seki_entries = user_dict.lookup("せき").expect("lookup failed");
        assert_eq!(seki_entries[0].word, "石", "{:?}", seki_entries);
        let sekka_entries = user_dict.lookup("せっか").expect("lookup failed");
        assert_eq!(
            sekka_entries.len(),
            1,
            "せっか should hold exactly one entry (石火): {:?}",
            sekka_entries
        );
        assert_eq!(sekka_entries[0].word, "石火");
        assert!(
            sekka_entries[0].last_selected > seki_entries[0].last_selected,
            "the outer registration of 石火 is recorded after the inner one of 石: {:?} vs {:?}",
            sekka_entries,
            seki_entries
        );
    }

    /// D-171/D-179: cancelling a nested registration step drops only that
    /// step - the outer step's own state, frozen since its own Ctrl-R, is
    /// left exactly as it was (`begin_registration`/`cancel_registration`
    /// never touch it) - and a second cancel then drops the outer step the
    /// same way, restoring the very first commit display.
    #[test]
    fn nested_cancel_returns_to_the_outer_step_before_ctrl_r() {
        let mut dict = MockDictionary::new();
        dict.add_entry("せっか", "赤化");
        dict.add_entry("せき", "石");
        dict.add_entry("か", "火");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        for ch in "Sekka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert_eq!(ctx.get_preedit(), "赤化");
        assert!(ctx.begin_registration());

        for ch in "Seki".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.active_mut().process_key('\0', true);
        ctx.absorb_registration_output();
        assert_eq!(
            ctx.registration_word(),
            Some("石".to_string()),
            "Seki is CaseBased input, so 石 (the dictionary candidate) outranks せき"
        );

        assert!(ctx.active_mut().begin_registration());

        for ch in "Ishi".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.absorb_registration_output();

        assert!(ctx.cancel_registration());
        assert!(ctx.is_registering());
        assert_eq!(ctx.registration_prompt(), Some("登録 ".to_string()));
        assert_eq!(
            ctx.registration_word(),
            Some("石".to_string()),
            "the outer step's own commit display from before its Ctrl-R must be untouched"
        );
        assert!(ctx.active().has_staged_candidate());

        assert!(ctx.cancel_registration());
        assert!(!ctx.is_registering());
        assert_eq!(ctx.get_preedit(), "赤化");
    }

    /// D-171's display rule: the registration popup lists every **nested**
    /// step's reading (not the outermost, which is shown separately via
    /// `registration_reading`) from the outside in, and the word being
    /// assembled is always the innermost step's own - an outer step's own
    /// in-progress typing is never shown while a nested step is active.
    #[test]
    fn registration_prompt_lists_the_inner_readings_from_outer_to_inner() {
        let mut ctx = SekkaContext::new();

        for ch in "Kenkou".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert!(ctx.begin_registration());

        for ch in "Touki".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.active_mut().process_key('\0', true);
        ctx.absorb_registration_output();
        assert!(ctx.active_mut().begin_registration());

        for ch in "Hakai".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.active_mut().process_key('\0', true);
        ctx.absorb_registration_output();
        assert!(ctx.active_mut().begin_registration());

        for ch in "Toukotsu".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.active_mut().process_key('\0', true);
        ctx.absorb_registration_output();
        assert!(ctx.active_mut().begin_registration());

        assert_eq!(ctx.registration_reading(), Some("けんこう"));
        assert_eq!(
            ctx.registration_prompt(),
            Some("とうき はかい とうこつ 登録 ".to_string())
        );
        assert_eq!(ctx.registration_word(), Some(String::new()));

        ctx.active_mut().process_key('T', false);
        ctx.active_mut().process_key('o', false);
        ctx.absorb_registration_output();
        assert_eq!(
            ctx.registration_word(),
            Some("To".to_string()),
            "an outer step's own in-progress typing is never shown"
        );
    }

    /// REG-05 applied to a nested step: an Enter with nothing ever typed
    /// into the innermost step is consumed but changes nothing - the
    /// nested session stays exactly as it was, one level deep.
    #[test]
    fn nested_enter_with_an_empty_inner_word_changes_nothing() {
        let mut dict = MockDictionary::new();
        dict.add_entry("せっか", "赤化");
        dict.add_entry("せき", "石");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        for ch in "Sekka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert!(ctx.begin_registration());

        for ch in "Seki".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.active_mut().process_key('\0', true);
        ctx.absorb_registration_output();
        assert!(ctx.active_mut().begin_registration());

        assert!(!ctx.finish_registration());
        assert_eq!(ctx.registration_prompt(), Some("せき 登録 ".to_string()));
    }

    // === D-181 / D-180: `finalize_for_reset` (Phase 10, 10-04) ===

    /// D-181: an explicit reset commits only the outermost step's reading -
    /// not the word being assembled and not the candidate staged before
    /// Ctrl-R - and ends registration entirely. The candidate staged right
    /// before Ctrl-R (石, from typing further into the inner step after
    /// `Seki` was staged) is committed and learned through the ordinary D-12
    /// flush that happens the moment a further character is typed (D-34,
    /// unrelated to and unaffected by `finalize_for_reset`); what
    /// `finalize_for_reset` itself must guarantee is that the reading being
    /// registered (せっか) never gets an entry of its own, since
    /// `finish_registration` (and its D-194 `record_selection` of the
    /// registered pair) is never reached.
    #[test]
    fn finalize_for_reset_commits_only_the_outermost_reading() {
        let mut dict = MockDictionary::new();
        dict.add_entry("せっか", "赤化");
        dict.add_entry("せき", "石");
        dict.add_entry("か", "火");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );
        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(dict), user_dict.clone()]);

        for ch in "Sekka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert!(ctx.begin_registration());

        for ch in "Seki".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.active_mut().process_key('\0', true);
        ctx.absorb_registration_output();

        for ch in "Ka".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.absorb_registration_output();
        assert_eq!(ctx.registration_word(), Some("石Ka".to_string()));

        ctx.finalize_for_reset();

        assert_eq!(ctx.poll_output(), Some("せっか".to_string()));
        assert!(!ctx.is_registering());
        assert_eq!(ctx.get_preedit(), "");
        assert!(!ctx.has_staged_candidate());
        assert_eq!(ctx.state(), ConversionState::Input);

        assert_eq!(
            user_dict.lookup("せき").expect("lookup failed"),
            vec![DictEntry::new("石").with_last_selected(1)],
            "the intermediate candidate is learned by the ordinary D-12 flush that fired \
             when 'K' was typed - unrelated to finalize_for_reset"
        );
        assert!(
            user_dict
                .lookup("せっか")
                .expect("lookup failed")
                .is_empty(),
            "the reading being registered must never get an entry - finish_registration \
             (and its D-194 `record_selection` of the registered pair) is never reached"
        );
    }

    /// D-181 / 10-RESEARCH.md Assumptions Log A3: with a nested registration
    /// in progress, an explicit reset still commits only the very outermost
    /// step's reading - it does not walk down to the nested step's own
    /// reading.
    #[test]
    fn finalize_for_reset_with_nested_registration_commits_the_outermost_reading() {
        let mut dict = MockDictionary::new();
        dict.add_entry("せっか", "赤化");
        dict.add_entry("せき", "石");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));

        for ch in "Sekka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert!(ctx.begin_registration());

        for ch in "Seki".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.active_mut().process_key('\0', true);
        ctx.absorb_registration_output();
        assert!(ctx.active_mut().begin_registration());

        for ch in "Ishi".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.absorb_registration_output();

        ctx.finalize_for_reset();

        assert_eq!(ctx.poll_output(), Some("せっか".to_string()));
        assert!(!ctx.is_registering());
    }

    /// D-15: outside registration, `finalize_for_reset` behaves exactly like
    /// `finalize_staged` - (a) committing and learning the word shown in the
    /// commit display state, and (b) committing the candidate selected
    /// during reselection.
    #[test]
    fn finalize_for_reset_outside_registration_matches_finalize_staged() {
        let mut dict = MockDictionary::new();
        dict.add_entry("せっか", "赤化");
        dict.add_entry("せき", "石");
        dict.add_entry("か", "火");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );
        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(dict), user_dict.clone()]);

        for ch in "Sekka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);

        ctx.finalize_for_reset();

        assert_eq!(ctx.poll_output(), Some("赤化".to_string()));
        assert_eq!(
            user_dict.lookup("せっか").expect("lookup failed"),
            vec![DictEntry::new("赤化").with_last_selected(1)],
            "outside registration, finalize_for_reset must still learn (D-15 unchanged)"
        );

        let mut dict2 = MockDictionary::new();
        dict2.add_entry("せき", "石");
        dict2.add_entry("せき", "席");
        let mut ctx2 = SekkaContext::new();
        ctx2.add_dictionary(Arc::new(dict2));

        commit_then_reselect(&mut ctx2, "Seki");
        ctx2.next_candidate();
        assert_eq!(ctx2.get_preedit(), "席");

        ctx2.finalize_for_reset();

        assert_eq!(ctx2.poll_output(), Some("席".to_string()));
    }

    /// D-180 / REG-10: `reset()` (a real focus loss) drops the whole nested
    /// registration session and releases every dictionary `Arc` its inner
    /// steps were holding - `Arc::strong_count` returns to what it was
    /// before registration began, and the same user dictionary path can be
    /// reopened. Afterward the context keeps working normally.
    #[test]
    fn reset_clears_nested_registration_and_releases_dictionary_handles() {
        let mut dict = MockDictionary::new();
        dict.add_entry("せっか", "赤化");
        dict.add_entry("せき", "石");
        let master: Arc<dyn Dictionary> = Arc::new(dict);

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict: Arc<dyn Dictionary> = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![master, user_dict.clone()]);
        // The count right after an ordinary (non-registering) set_dictionaries -
        // the local variable plus this context's own clone - is what `reset()`
        // must return to once the nested registration below is torn down.
        let normal_count = Arc::strong_count(&user_dict);

        for ch in "Sekka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert!(ctx.begin_registration());

        for ch in "Seki".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.active_mut().process_key('\0', true);
        ctx.absorb_registration_output();
        assert!(ctx.active_mut().begin_registration());

        assert!(
            Arc::strong_count(&user_dict) > normal_count,
            "each of the two nested inner steps clones the dictionary Arc"
        );

        ctx.reset();

        assert_eq!(
            Arc::strong_count(&user_dict),
            normal_count,
            "reset() must release every dictionary Arc the nested steps were holding"
        );
        assert!(!ctx.is_registering());
        assert!(ctx.poll_output().is_none());
        assert_eq!(ctx.get_preedit(), "");

        // The context keeps working normally afterward.
        for ch in "Sekka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert_eq!(ctx.get_preedit(), "赤化");
    }

    /// Feeds `Sekka`-style romaji, stages the first candidate with Ctrl-J, checks that the
    /// preedit shows `expected`, then commits it as it is (no reselection) and drains the
    /// output. This is the "first candidate confirmed as it stands" operation (D-192).
    fn commit_first_candidate_as_it_stands(ctx: &mut SekkaContext, input: &str, expected: &str) {
        for ch in input.chars() {
            ctx.process_key(ch, false);
        }
        assert!(
            ctx.process_key('\0', true),
            "Ctrl-J should place the first candidate in the preedit"
        );
        assert_eq!(
            ctx.get_preedit(),
            expected,
            "the first candidate of {input:?} should be {expected:?}"
        );
        assert!(
            ctx.flush_last_commit(),
            "the staged first candidate should be committed (and recorded)"
        );
        assert_eq!(ctx.poll_output(), Some(expected.to_string()));
    }

    /// Enters reselection for `input`, moves to the next candidate, checks that it is
    /// `expected` and confirms it, then flushes the recording (D-34).
    fn reselect_next_and_confirm(ctx: &mut SekkaContext, input: &str, expected: &str) {
        commit_then_reselect(ctx, input);
        ctx.next_candidate();
        assert_eq!(
            ctx.get_candidates()[ctx.get_candidate_index() as usize].display,
            expected,
            "the next candidate of {input:?} should be {expected:?}"
        );
        ctx.confirm();
        assert!(ctx.poll_output().is_none());
        assert!(ctx.flush_last_commit());
        ctx.poll_output();
    }

    /// The user dictionary's `last_selected` of `word` under `reading` (panics if absent).
    fn last_selected_of(user_dict: &UserDict, reading: &str, word: &str) -> u64 {
        user_dict
            .lookup(reading)
            .expect("user dictionary lookup failed")
            .into_iter()
            .find(|e| e.word == word)
            .unwrap_or_else(|| panic!("{word} is not recorded under {reading}"))
            .last_selected
    }

    #[test]
    fn mru_the_last_selected_word_leads_even_after_another_was_chosen_more_often() {
        // LEARN-01 / D-190 / D-192: the word chosen last leads, not the most frequent
        // one. 赤化 is dictionary-first and chosen five times as it stands; one choice of
        // 石火 then wins (5 against 1 would keep 赤化 under a count), and one choice of
        // 赤化 brings it back to the front (the consequence of A1).
        let mut master = MockDictionary::new();
        master.add_entry("せっか", "赤化");
        master.add_entry("せっか", "石火");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(master), user_dict.clone()]);

        for _ in 0..5 {
            commit_first_candidate_as_it_stands(&mut ctx, "Sekka", "赤化");
        }

        reselect_next_and_confirm(&mut ctx, "Sekka", "石火");
        commit_first_candidate_as_it_stands(&mut ctx, "Sekka", "石火");

        reselect_next_and_confirm(&mut ctx, "Sekka", "赤化");
        for ch in "Sekka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert_eq!(
            ctx.get_preedit(),
            "赤化",
            "one more choice of 赤化 puts it back at the front"
        );

        let words: Vec<String> = user_dict
            .lookup("せっか")
            .expect("user dictionary lookup failed")
            .into_iter()
            .map(|e| e.word)
            .collect();
        assert_eq!(
            words,
            vec!["赤化".to_string(), "石火".to_string()],
            "the user dictionary lists the words in the order they were last selected"
        );
    }

    #[test]
    fn mru_first_candidate_commit_is_recorded_as_the_latest_selection() {
        // LEARN-03 / D-192: confirming the dictionary-first, not yet learned word as it
        // stands records it with a sequence number; a later choice outranks it; and the
        // word that has become first through learning gets a fresh number when it is
        // confirmed as it stands again.
        let mut master = MockDictionary::new();
        master.add_entry("せっか", "赤化");
        master.add_entry("せっか", "石火");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(master), user_dict.clone()]);

        // (1) The unlearned, dictionary-first word confirmed as it stands is recorded.
        commit_first_candidate_as_it_stands(&mut ctx, "Sekka", "赤化");
        let recorded = user_dict.lookup("せっか").expect("lookup failed");
        assert_eq!(recorded.len(), 1, "only 赤化 is recorded: {recorded:?}");
        assert_eq!(recorded[0].word, "赤化");
        let a = recorded[0].last_selected;
        assert!(
            a >= 1,
            "a recorded selection has a sequence number >= 1: {a}"
        );

        // (2) Choosing 石火 afterwards gives it a larger number.
        reselect_next_and_confirm(&mut ctx, "Sekka", "石火");
        let b = last_selected_of(&user_dict, "せっか", "石火");
        assert!(b > a, "石火 chosen after 赤化 outranks it: a={a} b={b}");

        // (3) 石火 is now first; confirming it as it stands again takes a newer number.
        commit_first_candidate_as_it_stands(&mut ctx, "Sekka", "石火");
        let c = last_selected_of(&user_dict, "せっか", "石火");
        assert!(
            c > b,
            "the learned first candidate confirmed as it stands is recorded again: b={b} c={c}"
        );

        // (4) Choosing 赤化 again brings it to the front; the order follows the choices.
        reselect_next_and_confirm(&mut ctx, "Sekka", "赤化");
        let d = last_selected_of(&user_dict, "せっか", "赤化");
        assert!(
            d > c,
            "赤化 chosen last holds the largest number: c={c} d={d}"
        );
        for ch in "Sekka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert_eq!(ctx.get_preedit(), "赤化");
        let words: Vec<String> = user_dict
            .lookup("せっか")
            .expect("lookup failed")
            .into_iter()
            .map(|e| e.word)
            .collect();
        assert_eq!(words, vec!["赤化".to_string(), "石火".to_string()]);
    }

    #[test]
    fn mru_fuzzy_stage_orders_other_readings_by_last_selection() {
        // LEARN-02 / D-191 / D-145: the exact match (核 under かく) is always first, even
        // though it was never learned. In the fuzzy stage, words that came from other
        // readings (角 from かど, 鍵 from かぎ) follow the order they were last selected,
        // not how many times they were selected (鍵 twice, 角 once).
        //
        // `MockDictionary` has no SymSpell index of its own, so 角 and 鍵 reach the fuzzy
        // stage only through the index `record_selection` builds in the user dictionary.
        // That is why they are learned first; their tier is asserted as the evidence that
        // they really come from the fuzzy stage.
        let mut master = MockDictionary::new();
        master.add_entry("かく", "核");
        master.add_entry("かど", "角");
        master.add_entry("かぎ", "鍵");

        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(master), user_dict.clone()]);

        // 鍵 twice, 角 once, in this order: 角 is the last one selected.
        commit_first_candidate_as_it_stands(&mut ctx, "Kagi", "鍵");
        commit_first_candidate_as_it_stands(&mut ctx, "Kagi", "鍵");
        commit_first_candidate_as_it_stands(&mut ctx, "Kado", "角");

        let committed = commit_then_reselect(&mut ctx, "Kaku");
        assert_eq!(
            committed, "核",
            "the never-learned exact match leads the fuzzy-stage learned words"
        );
        let candidates = ctx.get_candidates();
        let displays: Vec<&str> = candidates.iter().map(|c| c.display.as_str()).collect();
        assert_eq!(displays[0], "核", "核 stays first: {displays:?}");
        let position = |word: &str| -> usize {
            displays.iter().position(|d| *d == word).unwrap_or_else(|| {
                panic!("{word} is missing from the Kaku candidates: {displays:?}")
            })
        };
        for word in ["角", "鍵"] {
            let tier = candidates[position(word)].tier;
            assert!(
                tier >= 1,
                "{word} must come from the fuzzy stage (tier >= 1), got {tier}: {displays:?}"
            );
        }
        assert!(
            position("角") < position("鍵"),
            "角 (selected last, once) comes before 鍵 (selected twice): {displays:?}"
        );

        // Discard the read-only Kaku conversion, then select 鍵 once more: it moves ahead.
        ctx.reset();
        commit_first_candidate_as_it_stands(&mut ctx, "Kagi", "鍵");
        let committed = commit_then_reselect(&mut ctx, "Kaku");
        assert_eq!(committed, "核");
        let displays: Vec<&str> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        let pos = |word: &str| displays.iter().position(|d| *d == word).unwrap();
        assert_eq!(displays[0], "核", "核 stays first: {displays:?}");
        assert!(
            pos("鍵") < pos("角"),
            "鍵 selected last now comes before 角: {displays:?}"
        );
    }

    // === Registration cursor (M004) ===

    /// Helper: a context in registration (one step) for the reading か,
    /// without any dictionary.
    fn registering_context() -> SekkaContext {
        let mut ctx = SekkaContext::new();
        for ch in "Ka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert!(ctx.begin_registration());
        ctx
    }

    /// The cursor moves by code point over a word mixing kanji, kana, a
    /// full-width symbol and an emoji; insertion goes in at the cursor and
    /// BackSpace/Delete remove the character before/after it. The display
    /// cursor is reported as a UTF-8 byte offset.
    #[test]
    fn registration_cursor_moves_by_code_point_over_multibyte_text() {
        let mut ctx = registering_context();
        assert_eq!(ctx.registration_cursor_byte_pos(), Some(0));
        for ch in "日本語＃😀".chars() {
            assert!(ctx.push_registration_draft(ch));
        }
        assert_eq!(ctx.registration_word(), Some("日本語＃😀".to_string()));
        assert_eq!(ctx.registration_cursor_byte_pos(), Some(16));

        assert!(ctx.move_registration_cursor(RegistrationCursorMove::Left));
        assert_eq!(ctx.registration_cursor_byte_pos(), Some(12));
        assert!(ctx.move_registration_cursor(RegistrationCursorMove::Left));
        assert_eq!(ctx.registration_cursor_byte_pos(), Some(9));

        for ch in "かな".chars() {
            assert!(ctx.push_registration_draft(ch));
        }
        assert_eq!(ctx.registration_word(), Some("日本語かな＃😀".to_string()));
        assert_eq!(ctx.registration_cursor_byte_pos(), Some(15));

        assert!(ctx.pop_registration_draft());
        assert_eq!(ctx.registration_word(), Some("日本語か＃😀".to_string()));
        assert_eq!(ctx.registration_cursor_byte_pos(), Some(12));

        assert!(ctx.move_registration_cursor(RegistrationCursorMove::Right));
        assert_eq!(ctx.registration_cursor_byte_pos(), Some(15));
        assert!(ctx.delete_registration_draft_forward());
        assert_eq!(ctx.registration_word(), Some("日本語か＃".to_string()));
        assert_eq!(ctx.registration_cursor_byte_pos(), Some(15));

        assert!(ctx.move_registration_cursor(RegistrationCursorMove::Home));
        assert!(ctx.delete_registration_draft_forward());
        assert_eq!(ctx.registration_word(), Some("本語か＃".to_string()));
        assert_eq!(ctx.registration_cursor_byte_pos(), Some(0));
    }

    /// E1/E2/E6: Left and BackSpace at the start, Right and Delete at the
    /// end, any of them on an empty word, and repeated Home/End change
    /// nothing.
    #[test]
    fn registration_cursor_boundaries_change_nothing() {
        let mut ctx = registering_context();
        assert!(!ctx.move_registration_cursor(RegistrationCursorMove::Left));
        assert!(!ctx.move_registration_cursor(RegistrationCursorMove::Right));
        assert!(!ctx.move_registration_cursor(RegistrationCursorMove::Home));
        assert!(!ctx.move_registration_cursor(RegistrationCursorMove::End));
        assert!(!ctx.delete_registration_draft_forward());
        assert!(!ctx.pop_registration_draft());
        assert_eq!(ctx.registration_word(), Some(String::new()));
        assert_eq!(ctx.registration_cursor_byte_pos(), Some(0));

        for ch in "石火".chars() {
            ctx.push_registration_draft(ch);
        }
        assert!(!ctx.move_registration_cursor(RegistrationCursorMove::Right));
        assert!(!ctx.delete_registration_draft_forward());
        assert!(!ctx.move_registration_cursor(RegistrationCursorMove::End));
        assert_eq!(ctx.registration_cursor_byte_pos(), Some(6));

        assert!(ctx.move_registration_cursor(RegistrationCursorMove::Home));
        assert!(!ctx.move_registration_cursor(RegistrationCursorMove::Home));
        assert!(!ctx.move_registration_cursor(RegistrationCursorMove::Left));
        assert!(!ctx.pop_registration_draft());
        assert_eq!(ctx.registration_word(), Some("石火".to_string()));
        assert_eq!(ctx.registration_cursor_byte_pos(), Some(0));
    }

    /// The context-level precondition: while the innermost step has romaji
    /// being typed, a staged candidate or an open candidate window,
    /// `move_registration_cursor` and `delete_registration_draft_forward`
    /// themselves change nothing and confirm nothing. (The cursor keys commit
    /// that inner state first in capi's `handle_registration_key`, M007; see
    /// its `registration_cursor_keys_commit_first_*` tests.)
    #[test]
    fn registration_cursor_methods_need_an_idle_inner_step() {
        let mut dict = MockDictionary::new();
        dict.add_entry("せき", "石");
        dict.add_entry("せき", "席");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(dict));
        for ch in "Seki".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert!(ctx.begin_registration());
        for ch in "+-".chars() {
            ctx.push_registration_draft(ch);
        }
        assert!(ctx.move_registration_cursor(RegistrationCursorMove::Left));

        let all_moves = |ctx: &mut SekkaContext| {
            for motion in [
                RegistrationCursorMove::Left,
                RegistrationCursorMove::Right,
                RegistrationCursorMove::Home,
                RegistrationCursorMove::End,
            ] {
                assert!(!ctx.move_registration_cursor(motion), "{motion:?}");
            }
            assert!(!ctx.delete_registration_draft_forward());
        };

        // Romaji being typed.
        for ch in "Seki".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        let word = ctx.registration_word();
        let pos = ctx.registration_cursor_byte_pos();
        all_moves(&mut ctx);
        ctx.absorb_registration_output();
        assert_eq!(ctx.registration_word(), word);
        assert_eq!(ctx.registration_cursor_byte_pos(), pos);

        // A staged candidate.
        ctx.active_mut().process_key('\0', true);
        ctx.absorb_registration_output();
        assert_eq!(ctx.registration_word(), Some("+石-".to_string()));
        let pos = ctx.registration_cursor_byte_pos();
        all_moves(&mut ctx);
        ctx.absorb_registration_output();
        assert_eq!(ctx.registration_word(), Some("+石-".to_string()));
        assert_eq!(ctx.registration_cursor_byte_pos(), pos);
        assert!(ctx.active().has_staged_candidate());

        // The candidate window.
        ctx.active_mut().process_key('\0', true);
        assert_eq!(ctx.active().state(), ConversionState::Selecting);
        let index = ctx.active().get_candidate_index();
        all_moves(&mut ctx);
        ctx.absorb_registration_output();
        assert_eq!(ctx.active().state(), ConversionState::Selecting);
        assert_eq!(ctx.active().get_candidate_index(), index);
        assert_eq!(ctx.registration_word(), Some("+石-".to_string()));
        assert_eq!(ctx.registration_cursor_byte_pos(), pos);
    }

    /// SC3/E4/E5: in a nested registration each step keeps its own cursor;
    /// the inner step's registered word goes into the outer word at the
    /// outer cursor and the outer cursor moves past it; Enter then registers
    /// exactly the word on screen.
    #[test]
    fn nested_registration_inserts_the_inner_word_at_the_outer_cursor() {
        let mut dict = MockDictionary::new();
        dict.add_entry("せっか", "赤化");
        dict.add_entry("せき", "石");
        dict.add_entry("か", "火");
        dict.add_entry("いし", "石");
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );
        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(dict), user_dict.clone()]);

        for ch in "Sekka".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert!(ctx.begin_registration());

        // Outer word: 火, cursor moved to its start.
        for ch in "Ka".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.active_mut().process_key('\0', true);
        assert!(ctx.active_mut().flush_last_commit());
        ctx.absorb_registration_output();
        assert_eq!(ctx.registration_word(), Some("火".to_string()));
        assert_eq!(ctx.registration_cursor_byte_pos(), Some(3));
        assert!(ctx.move_registration_cursor(RegistrationCursorMove::Home));

        // Nested step for せき, with its own cursor starting at 0.
        for ch in "Seki".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.active_mut().process_key('\0', true);
        assert!(ctx.active_mut().begin_registration());
        assert_eq!(ctx.registration_word(), Some(String::new()));
        assert_eq!(ctx.registration_cursor_byte_pos(), Some(0));
        for ch in "Ishi".chars() {
            ctx.active_mut().process_key(ch, false);
        }
        ctx.active_mut().process_key('\0', true);
        assert!(ctx.finish_registration());
        ctx.absorb_registration_output();

        assert_eq!(ctx.registration_word(), Some("石火".to_string()));
        assert_eq!(ctx.registration_cursor_byte_pos(), Some(3));

        assert!(ctx.finish_registration());
        ctx.absorb_registration_output();
        assert_eq!(ctx.poll_output(), Some("石火".to_string()));
        let entries = user_dict.lookup("せっか").expect("lookup failed");
        assert_eq!(entries[0].word, "石火", "{:?}", entries);
    }

    // === M005: the prefix/suffix marker `>` ===

    /// Types `input` one character at a time, presses Ctrl-J and returns every
    /// candidate display of the staged list (the list `begin_reselect` restores).
    fn affix_displays(ctx: &mut SekkaContext, input: &str) -> Vec<String> {
        commit_then_reselect(ctx, input);
        ctx.get_candidates()
            .iter()
            .map(|c| c.display.clone())
            .collect()
    }

    /// A real-format master dictionary (write_dict + mmap, so the SymSpell and romaji
    /// indexes exist exactly as in production) holding prefix/suffix keys next to
    /// ordinary keys, mirroring SKK-JISYO.L (`あの> /彼の/`, `>てき /的/`,
    /// `ちょう> /超/長/`, `> /〉/`, `かん> /寒/`).
    fn affix_master_dict(tmp: &Path) -> ImmutableFileDict {
        let mut entries: BTreeMap<String, Vec<DictEntry>> = BTreeMap::new();
        entries.insert("あの>".to_string(), vec![DictEntry::new("彼の")]);
        entries.insert(">てき".to_string(), vec![DictEntry::new("的")]);
        entries.insert(
            "ちょう>".to_string(),
            vec![DictEntry::new("超"), DictEntry::new("長")],
        );
        entries.insert(">".to_string(), vec![DictEntry::new("〉")]);
        entries.insert("かん>".to_string(), vec![DictEntry::new("寒")]);
        entries.insert("ちょ>".to_string(), vec![DictEntry::new("著")]);
        entries.insert("ちょう".to_string(), vec![DictEntry::new("蝶")]);
        entries.insert("てき".to_string(), vec![DictEntry::new("敵")]);
        let path = tmp.join("affix.dict");
        dict_format::write_dict(&path, &entries).expect("write_dict failed");
        ImmutableFileDict::open(&path).expect("failed to open the dictionary")
    }

    #[test]
    fn a_prefix_reading_is_looked_up_as_one_whole_reading_with_the_dictionary_word_first() {
        // SC1: `chou>` Ctrl-J looks up ちょう> exactly; the dictionary words lead even
        // for lowercase input, then the D-05 generated candidates follow.
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(affix_master_dict(tmp.path())));

        let staged = commit_then_reselect(&mut ctx, "chou>");
        assert_eq!(staged, "超");
        let displays: Vec<String> = ctx
            .get_candidates()
            .iter()
            .map(|c| c.display.clone())
            .collect();
        assert_eq!(
            displays,
            vec!["超", "長", "ちょう>", "チョウ>", "ｃｈｏｕ＞", "chou>"],
            "no fuzzy hit (著 of ちょ>, 蝶 of ちょう) may join a marked reading (M9)"
        );
        // E6: the candidate window cycles through the prefix candidates (one step
        // at a time with `next_candidate`; Ctrl-J moves by page since M013).
        ctx.next_candidate();
        assert_eq!(ctx.get_preedit(), "長");
    }

    #[test]
    fn a_suffix_reading_and_a_lone_marker_are_looked_up_exactly() {
        // SC2 / E1: `>teki` -> >てき (的), `>` alone -> > (〉).
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(affix_master_dict(tmp.path())));

        let displays = affix_displays(&mut ctx, ">teki");
        assert_eq!(
            displays,
            vec!["的", ">てき", ">テキ", "＞ｔｅｋｉ", ">teki"]
        );
        ctx.reset();

        let displays = affix_displays(&mut ctx, ">");
        assert_eq!(displays, vec!["〉", ">", ">", "＞", ">"]);
    }

    #[test]
    fn n_before_the_marker_becomes_n_kana_and_an_unknown_marked_reading_gets_generated_candidates()
    {
        // E2: `kan>` reads かん>. SC1: `chou>kousoku` is one reading ちょう>こうそく; the
        // dictionary does not have it, so only the D-05 generated candidates appear.
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(affix_master_dict(tmp.path())));

        let displays = affix_displays(&mut ctx, "kan>");
        assert_eq!(displays, vec!["寒", "かん>", "カン>", "ｋａｎ＞", "kan>"]);
        ctx.reset();

        let displays = affix_displays(&mut ctx, "chou>kousoku");
        assert_eq!(
            displays,
            vec![
                "ちょう>こうそく",
                "チョウ>コウソク",
                "ｃｈｏｕ＞ｋｏｕｓｏｋｕ",
                "chou>kousoku"
            ]
        );
    }

    #[test]
    fn backspace_after_a_prefix_conversion_reverts_to_its_romaji() {
        // E8 / D-160: the staged prefix reverts to its raw romaji `chou>` (and, as
        // D-160 does for every staged word, its last character is deleted).
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(affix_master_dict(tmp.path())));

        for ch in "chou>".chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
        assert_eq!(ctx.get_preedit(), "超");
        assert!(ctx.backspace());
        assert_eq!(ctx.get_preedit(), "chou");
        assert!(ctx.poll_output().is_none());
        ctx.process_key('>', false);
        ctx.process_key('\0', true);
        assert_eq!(ctx.get_preedit(), "超");
    }

    #[test]
    fn a_marked_buffer_committed_without_ctrl_j_is_the_typed_text() {
        // SC3 / N1: without Ctrl-J the buffer goes out exactly as typed, the same
        // string D-158 used to commit (`a` then `>` appended, then `b` ...).
        let mut ctx = SekkaContext::new();
        for ch in "a>b".chars() {
            ctx.process_key(ch, false);
        }
        assert_eq!(ctx.get_preedit(), "a>b");
        assert!(ctx.commit_with_trailing_char(' '));
        assert_eq!(ctx.poll_output(), Some("a>b ".to_string()));

        ctx.process_key('>', false);
        assert!(ctx.commit_with_trailing_char(' '));
        assert_eq!(ctx.poll_output(), Some("> ".to_string()));

        ctx.process_key('>', false);
        assert!(ctx.commit_raw_romaji());
        assert_eq!(ctx.poll_output(), Some(">".to_string()));
    }

    #[test]
    fn prefix_and_suffix_keys_never_leak_into_an_ordinary_conversion_of_the_master_dictionary() {
        // SC4: before M005, `ano` reached あの> through SymSpell path 3 (deleting the
        // `>` gives あの), `teki` reached >てき the same way, and `chou` reached ちょう>
        // through SymSpell and the romaji index (`chou>`). None of those words may
        // appear in an ordinary conversion now.
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let mut ctx = SekkaContext::new();
        ctx.add_dictionary(Arc::new(affix_master_dict(tmp.path())));

        for (input, leaked) in [
            ("ano", "彼の"),
            ("Ano", "彼の"),
            ("teki", "的"),
            ("Teki", "的"),
            ("chou", "超"),
            ("Chou", "長"),
            ("Cho", "著"),
        ] {
            let displays = affix_displays(&mut ctx, input);
            assert!(
                !displays.iter().any(|d| d == leaked),
                "{} must not offer {} (a prefix/suffix-only word): {:?}",
                input,
                leaked,
                displays
            );
            ctx.reset();
        }
        // The ordinary words themselves are still found.
        assert!(affix_displays(&mut ctx, "Teki").contains(&"敵".to_string()));
        ctx.reset();
        assert!(affix_displays(&mut ctx, "Chou").contains(&"蝶".to_string()));
    }

    #[test]
    fn marked_records_in_the_user_dictionary_are_kept_and_used_only_by_marked_conversions() {
        // SC4 / N5: a record an older version learned under あの> stays in the user
        // dictionary untouched; it no longer reaches the ordinary `ano` conversion
        // through the user dictionary's own SymSpell/romaji index, but a marked
        // conversion `ano>` still finds it.
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );
        user_dict
            .record_selection("あの>", "彼の")
            .expect("record_selection failed");
        user_dict
            .record_selection("ちょう>", "超")
            .expect("record_selection failed");

        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![user_dict.clone()]);

        for (input, leaked) in [("ano", "彼の"), ("Ano", "彼の"), ("Chou", "超")] {
            let displays = affix_displays(&mut ctx, input);
            assert!(
                !displays.iter().any(|d| d == leaked),
                "{} must not offer {} from the user dictionary: {:?}",
                input,
                leaked,
                displays
            );
            ctx.reset();
        }
        assert_eq!(commit_then_reselect(&mut ctx, "ano>"), "彼の");
        ctx.reset();

        let kept = user_dict.lookup("あの>").expect("lookup failed");
        assert_eq!(kept.len(), 1, "{:?}", kept);
        assert_eq!(kept[0].word, "彼の");
    }

    #[test]
    fn learning_uses_the_marked_reading_only_for_a_marked_conversion() {
        // SC1: committing 超 learns it under ちょう> (and promotes 長 after it was
        // chosen). SC4: an ordinary conversion never learns under a marked reading.
        let tmp = tempfile::tempdir().expect("failed to create a temporary directory");
        let user_dict = Arc::new(
            UserDict::open(tmp.path().join("user_dict"))
                .expect("failed to open the user dictionary"),
        );
        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![
            Arc::new(affix_master_dict(tmp.path())),
            user_dict.clone(),
        ]);

        // Choose 長 for `chou>` and commit it with the next key (D-12).
        commit_then_reselect(&mut ctx, "chou>");
        ctx.next_candidate();
        ctx.confirm();
        assert!(ctx.flush_last_commit());
        assert_eq!(ctx.poll_output(), Some("長".to_string()));
        let learned = user_dict.lookup("ちょう>").expect("lookup failed");
        assert_eq!(learned[0].word, "長", "{:?}", learned);
        assert_eq!(commit_then_reselect(&mut ctx, "chou>"), "長");
        ctx.reset();

        // Every candidate of the ordinary `Ano` / `Teki` conversions, once chosen and
        // committed, is learned under a reading without the marker.
        for input in ["Ano", "Teki", "Chou"] {
            let count = affix_displays(&mut ctx, input).len();
            ctx.reset();
            for index in 0..count {
                commit_then_reselect(&mut ctx, input);
                for _ in 0..index {
                    ctx.next_candidate();
                }
                ctx.confirm();
                ctx.flush_last_commit();
                ctx.poll_output();
            }
        }
        let all = user_dict.prefix_search("").expect("prefix_search failed");
        let marked: Vec<&String> = all
            .iter()
            .map(|(reading, _)| reading)
            .filter(|reading| reading.contains('>'))
            .collect();
        assert_eq!(marked, vec!["ちょう>"], "{:?}", all);
    }

    // === #9: deleting a dictionary entry ===

    /// Converts `input` and stages its first candidate
    fn stage(ctx: &mut SekkaContext, input: &str) {
        for ch in input.chars() {
            ctx.process_key(ch, false);
        }
        ctx.process_key('\0', true);
    }

    /// #9: a word only the user dictionary has (registered) is removed, not
    /// hidden, and the staged candidate becomes the first one left.
    #[test]
    fn purging_a_registered_word_removes_it_without_hiding() {
        let mut dict = MockDictionary::new();
        dict.add_entry("かんじ", "漢字");
        let (mut ctx, user_dict, _tmp) = context_with_user_dict(dict);
        user_dict.record_selection("かんじ", "幹事").unwrap();

        stage(&mut ctx, "Kanji");
        assert_eq!(ctx.get_preedit(), "幹事");
        assert!(ctx.begin_purge());
        assert!(ctx.is_purging());
        assert!(ctx.confirm_purge());
        assert_eq!(ctx.get_preedit(), "漢字");
        assert!(user_dict.lookup("かんじ").unwrap().is_empty());
        assert!(user_dict.hidden_words("かんじ").unwrap().is_empty());
        assert_eq!(
            ctx.purge_prompt().as_deref(),
            Some("削除 幹事（かんじ）を辞書から消した")
        );
        ctx.clear_purge_notice();
        assert_eq!(ctx.purge_prompt(), None);
    }

    /// #9: a master word that was learned loses its learning and is hidden,
    /// so it comes back neither first nor at its master position; recording
    /// it again (registering it) brings it back.
    #[test]
    fn purging_a_learned_master_word_hides_it_until_it_is_registered_again() {
        let mut dict = MockDictionary::new();
        dict.add_entry("かんじ", "漢字");
        dict.add_entry("かんじ", "感じ");
        let (mut ctx, user_dict, _tmp) = context_with_user_dict(dict);
        user_dict.record_selection("かんじ", "感じ").unwrap();

        stage(&mut ctx, "Kanji");
        assert_eq!(ctx.get_preedit(), "感じ");
        assert!(ctx.begin_purge());
        assert!(ctx.confirm_purge());
        assert_eq!(ctx.get_preedit(), "漢字");
        assert!(user_dict.lookup("かんじ").unwrap().is_empty());
        assert_eq!(user_dict.hidden_words("かんじ").unwrap(), vec!["感じ"]);
        ctx.reset();

        stage(&mut ctx, "Kanji");
        let shown: Vec<String> = ctx
            .last_commit
            .as_ref()
            .unwrap()
            .candidates
            .iter()
            .map(|c| c.display.clone())
            .collect();
        assert!(!shown.contains(&"感じ".to_string()), "{shown:?}");
        ctx.reset();

        // Registering it again (a recording of the word) brings it back first.
        user_dict.record_selection("かんじ", "感じ").unwrap();
        assert!(user_dict.hidden_words("かんじ").unwrap().is_empty());
        stage(&mut ctx, "Kanji");
        assert_eq!(ctx.get_preedit(), "感じ");
    }

    /// #9: an okuri-ari candidate is named with its stem and `*`, and
    /// deleting it hides the stem under the okuri-ari key.
    #[test]
    fn purging_an_okuri_ari_candidate_hides_its_stem_under_the_okuri_ari_key() {
        let mut dict = MockDictionary::new();
        dict.add_entry("かんj", "感");
        let (mut ctx, user_dict, _tmp) = context_with_user_dict(dict);

        stage(&mut ctx, "kanJi");
        assert_eq!(ctx.get_preedit(), "感じ");
        assert!(ctx.begin_purge());
        assert_eq!(
            ctx.purge_prompt().as_deref(),
            Some("削除 感じ（かん*）を辞書から消す？（Enter: 消す／Esc: やめる）")
        );
        assert!(ctx.confirm_purge());
        assert_eq!(user_dict.hidden_words("かんj").unwrap(), vec!["感"]);
        assert_ne!(ctx.get_preedit(), "感じ");
    }

    /// #9: without a writable dictionary nothing is deleted, the candidates
    /// stay, and the notice says so (no silent failure).
    #[test]
    fn purging_without_a_user_dictionary_says_it_cannot() {
        let mut dict = MockDictionary::new();
        dict.add_entry("かんじ", "漢字");
        let mut ctx = SekkaContext::new();
        ctx.set_dictionaries(vec![Arc::new(dict)]);

        stage(&mut ctx, "Kanji");
        assert!(ctx.begin_purge());
        assert!(ctx.confirm_purge());
        assert_eq!(ctx.get_preedit(), "漢字");
        assert_eq!(
            ctx.purge_prompt().as_deref(),
            Some("削除 漢字（かんじ）を消せない（書き込めるユーザー辞書が無い）")
        );
    }

    /// #9: Ctrl-X is not taken while a hint is typed after Ctrl-J or with
    /// romaji typed, and a reset drops a deletion in progress.
    #[test]
    fn purging_needs_a_staged_candidate_and_a_reset_drops_it() {
        let mut dict = MockDictionary::new();
        dict.add_entry("かんじ", "漢字");
        let (mut ctx, _user_dict, _tmp) = context_with_user_dict(dict);

        assert!(!ctx.begin_purge());
        ctx.process_key('k', false);
        assert!(!ctx.begin_purge());
        ctx.reset();

        stage(&mut ctx, "Kanji");
        assert!(ctx.begin_purge());
        ctx.reset();
        assert!(!ctx.is_purging());
        assert_eq!(ctx.purge_prompt(), None);
    }
}

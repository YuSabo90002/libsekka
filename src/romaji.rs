// SPDX-FileCopyrightText: 2026 yuta <yusabo90002@gmail.com>
//
// SPDX-License-Identifier: GPL-3.0-or-later

//! Romaji-to-kana conversion state machine
//!
//! Implements Sekka's own romaji rules, based on the SKK romaji table. Input is
//! fed one character at a time and kana is emitted as soon as a complete rule
//! matches.

use std::collections::HashMap;

/// A romaji conversion rule
///
/// Defines the kana output and the unconsumed input remainder for one romaji
/// input pattern.
#[derive(Debug, Clone)]
struct RomajiRule {
    /// The romaji input pattern (e.g. "ka").
    input: String,
    /// The kana this converts to (e.g. "か").
    output: String,
    /// Unconsumed input (e.g. the next consonant kept when handling a sokuon).
    remaining: String,
}

/// Romaji-to-kana converter
///
/// A state machine that processes input one character at a time and emits kana as
/// soon as a rule matches.
pub struct RomajiConverter {
    /// The current unconverted buffer.
    buffer: String,
    /// The romaji rule table.
    rules: Vec<RomajiRule>,
    /// Map from input pattern to rule, for fast lookup.
    rule_map: HashMap<String, usize>,
}

impl Default for RomajiConverter {
    fn default() -> Self {
        Self::new()
    }
}

impl RomajiConverter {
    /// Creates a new romaji converter
    pub fn new() -> Self {
        let rules = build_romaji_rules();
        let mut rule_map = HashMap::new();
        for (i, rule) in rules.iter().enumerate() {
            rule_map.insert(rule.input.clone(), i);
        }
        RomajiConverter {
            buffer: String::new(),
            rules,
            rule_map,
        }
    }

    /// Feeds one character and returns the list of settled kana strings
    ///
    /// The input character is normalized to lowercase before being appended to
    /// the buffer. Detecting uppercase is the caller's job.
    pub fn feed(&mut self, ch: char) -> Vec<String> {
        let lower = ch.to_ascii_lowercase();
        self.buffer.push(lower);
        self.try_convert()
    }

    /// Forcibly converts and emits whatever unconverted text is left in the buffer
    ///
    /// A lone "n" becomes "ん". Any other unconverted text is emitted as it is.
    pub fn flush(&mut self) -> Vec<String> {
        let mut result = Vec::new();
        if !self.buffer.is_empty() {
            // A lone "n" becomes "ん".
            if self.buffer == "n" {
                result.push("ん".to_string());
            } else {
                // Emit whatever cannot be converted as it is.
                result.push(self.buffer.clone());
            }
            self.buffer.clear();
        }
        result
    }

    /// Resets the converter state
    pub fn reset(&mut self) {
        self.buffer.clear();
    }

    /// Returns a reference to the current unconverted buffer
    pub fn buffer(&self) -> &str {
        &self.buffer
    }

    /// Matches the buffer contents against the rules and converts as much as possible
    fn try_convert(&mut self) -> Vec<String> {
        let mut result = Vec::new();

        loop {
            if self.buffer.is_empty() {
                break;
            }

            // Look for an exactly matching rule.
            if let Some(&idx) = self.rule_map.get(&self.buffer) {
                let rule = &self.rules[idx];
                result.push(rule.output.clone());
                let remaining = rule.remaining.clone();
                self.buffer = remaining;
                continue;
            }

            // "n" + consonant (other than "n" or "y") -> emit "ん" and keep the consonant.
            // "n'" -> "ん".
            if self.buffer.starts_with('n') && self.buffer.len() >= 2 {
                let second = self.buffer.chars().nth(1).unwrap();
                if second == '\'' {
                    result.push("ん".to_string());
                    self.buffer = self.buffer[2..].to_string();
                    continue;
                }
                // "n" + vowel, "n" + "y" and "n" + "n" are handled by the rules;
                // an "n" before any other consonant becomes "ん".
                if second != 'a'
                    && second != 'i'
                    && second != 'u'
                    && second != 'e'
                    && second != 'o'
                    && second != 'y'
                    && second != 'n'
                {
                    result.push("ん".to_string());
                    self.buffer = self.buffer[1..].to_string();
                    continue;
                }
            }

            // Sokuon handling: the same consonant repeated (except nn).
            if self.buffer.len() >= 2 {
                let chars: Vec<char> = self.buffer.chars().collect();
                if chars[0] == chars[1]
                    && chars[0] != 'a'
                    && chars[0] != 'i'
                    && chars[0] != 'u'
                    && chars[0] != 'e'
                    && chars[0] != 'o'
                    && chars[0] != 'n'
                {
                    result.push("っ".to_string());
                    self.buffer = self.buffer[1..].to_string();
                    continue;
                }
            }

            // Check whether a match is still possible (prefix match).
            let has_prefix_match = self
                .rules
                .iter()
                .any(|rule| rule.input.starts_with(&self.buffer));

            if has_prefix_match {
                // An exact match is still possible, so wait for more input.
                break;
            }

            // Nothing matches: emit the first character and retry.
            let first_char = self.buffer.remove(0);
            result.push(first_char.to_string());
        }

        result
    }
}

/// Strictly decides whether the entire buffer (down to the last character) is
/// convertible through the romaji table (D-26)
///
/// The exact opposite of `try_convert` (which passes unknown characters through by
/// emitting the first one): a single non-matching character makes this return
/// `false` immediately (the equivalent of the "err" case in upstream
/// `sekka--roman->hiragana-with-hash`). Sokuon and "ん" handling trace the same
/// logic as `try_convert`. Input that ends with a lone trailing `n` counts as
/// `true` (because `flush` will emit `ん`).
///
/// This function is used only for the branch decision in
/// `classify_input_shape` and for whether the symbol rules apply
/// (`romaji_to_kana`). A symbol rule (`.`, `z.`, ...) counts as convertible.
pub fn is_strictly_convertible(input: &str) -> bool {
    strict_tail(input).is_some_and(|tail| tail.is_empty() || tail == "n")
}

/// How a romaji input ends, for the real-time guide
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RomajiEnding {
    /// Every character converts ([`is_strictly_convertible`] is `true`)
    Complete,
    /// Every character converts so far, but the last ones wait for more input
    /// (a consonant typed without its vowel, such as the `h` of `koreh`)
    Pending,
    /// A character can never convert, whatever comes next
    Dead,
}

/// Tells how `input` ends: complete, waiting for more input, or past any romaji
///
/// The same walk as [`is_strictly_convertible`] (case is ignored), so `Complete`
/// is exactly the inputs it accepts.
pub fn romaji_ending(input: &str) -> RomajiEnding {
    match strict_tail(input) {
        None => RomajiEnding::Dead,
        Some(tail) if tail.is_empty() || tail == "n" => RomajiEnding::Complete,
        Some(_) => RomajiEnding::Pending,
    }
}

/// The longest start of `input` that is complete romaji, for an input that is
/// [`RomajiEnding::Pending`]
///
/// Drops the last character until what is left is no longer pending (`koreh` ->
/// `kore`, `itt` -> `i`, `ky` -> ``). Returns `None` when `input` is not pending.
/// `input` is romaji typed on the keyboard, so every character is one byte wide
/// when it is pending.
pub fn complete_prefix(input: &str) -> Option<&str> {
    if romaji_ending(input) != RomajiEnding::Pending {
        return None;
    }
    let mut end = input.len();
    while end > 0 && romaji_ending(&input[..end]) == RomajiEnding::Pending {
        end -= 1;
    }
    Some(&input[..end])
}

/// Walks `input` through the romaji table as [`is_strictly_convertible`] does and
/// returns the part still waiting for more input (`""` when nothing is left, `"n"`
/// for a trailing `n`), or `None` when a character can never convert
///
/// A symbol rule (`SYMBOL_RULES`) ends the romaji before it, so romaji still
/// waiting for more input there can never convert.
fn strict_tail(input: &str) -> Option<String> {
    let conv = RomajiConverter::new();
    let mut tail = String::new();
    for piece in split_symbols(input) {
        match piece {
            Piece::Romaji(romaji) => tail = strict_romaji_tail(&conv, romaji)?,
            Piece::Symbol(_) if tail.is_empty() || tail == "n" => tail.clear(),
            Piece::Symbol(_) => return None,
        }
    }
    Some(tail)
}

/// The walk of [`strict_tail`] over romaji without a symbol rule in it
fn strict_romaji_tail(conv: &RomajiConverter, input: &str) -> Option<String> {
    let mut buffer = String::new();

    for ch in input.chars() {
        buffer.push(ch.to_ascii_lowercase());

        loop {
            if buffer.is_empty() {
                break;
            }

            if let Some(&idx) = conv.rule_map.get(&buffer) {
                buffer = conv.rules[idx].remaining.clone();
                continue;
            }

            // "n" + consonant (other than "n" or "y") -> "ん" and keep the consonant. "n'" -> "ん".
            if buffer.starts_with('n') && buffer.len() >= 2 {
                let second = buffer.chars().nth(1).unwrap();
                if second == '\'' {
                    buffer = buffer[2..].to_string();
                    continue;
                }
                if !matches!(second, 'a' | 'i' | 'u' | 'e' | 'o' | 'y' | 'n') {
                    buffer = buffer[1..].to_string();
                    continue;
                }
            }

            // Sokuon handling: the same consonant repeated (except nn).
            if buffer.len() >= 2 {
                let chars: Vec<char> = buffer.chars().collect();
                if chars[0] == chars[1] && !matches!(chars[0], 'a' | 'i' | 'u' | 'e' | 'o' | 'n') {
                    buffer = buffer[1..].to_string();
                    continue;
                }
            }

            // Check whether a match is still possible (prefix match).
            let has_prefix_match = conv
                .rules
                .iter()
                .any(|rule| rule.input.starts_with(buffer.as_str()));
            if has_prefix_match {
                break;
            }

            // try_convert would pass the character through here; the strict check returns false.
            return None;
        }
    }

    Some(buffer)
}

/// Converts a whole romaji string into kana
///
/// This is the one production romaji-to-kana conversion (stem, okurigana, a
/// reading with digits replaced by `#`, and the buffer of symbol input). Tests
/// call this instead of copying the steps (ROMA-08, D-216).
///
/// The symbol rules (`SYMBOL_RULES`) apply only when all of `romaji` converts
/// ([`is_strictly_convertible`]): in anything else (`3.14`, `mr.`) every symbol
/// stays as typed, so that a dictionary reading written with it is still found.
pub fn romaji_to_kana(romaji: &str) -> String {
    convert_pieces(if is_strictly_convertible(romaji) {
        split_symbols(romaji)
    } else {
        vec![Piece::Romaji(romaji)]
    })
}

/// Converts the stem and the okurigana of one input, split at the byte `at`
///
/// Like [`romaji_to_kana`] on each part, but the symbol rules apply only when the
/// whole input converts: the `.` of `.NET` stays as typed.
///
/// A consonant doubled across the split is a sokuon that belongs to the stem, as
/// in SKK: `NesSuru` is ねっ + する (熱する, `ねっs` in SKK-JISYO.L), while
/// `NeSsuru` is ね + っする.
pub fn stem_and_okuri_to_kana(romaji: &str, at: usize) -> (String, String) {
    let (stem, okuri) = romaji.split_at(at);
    let (stem, sokuon) = match stem.chars().last() {
        Some(last) if is_doubled_consonant(last, okuri) => (&stem[..stem.len() - 1], "っ"),
        _ => (stem, ""),
    };
    let (stem_kana, okuri_kana) = if is_strictly_convertible(romaji) {
        (romaji_to_kana(stem), romaji_to_kana(okuri))
    } else {
        (
            convert_pieces(vec![Piece::Romaji(stem)]),
            convert_pieces(vec![Piece::Romaji(okuri)]),
        )
    };
    (stem_kana + sokuon, okuri_kana)
}

/// Whether `last` and the first letter of `next` are the same consonant, which
/// the converter reads as a sokuon (`nn` is ん, not a sokuon)
fn is_doubled_consonant(last: char, next: &str) -> bool {
    last.is_ascii_alphabetic()
        && !matches!(last.to_ascii_lowercase(), 'a' | 'i' | 'u' | 'e' | 'o' | 'n')
        && next.starts_with(|c: char| c.eq_ignore_ascii_case(&last))
}

/// Converts the pieces in order, each romaji part on its own
fn convert_pieces(pieces: Vec<Piece<'_>>) -> String {
    let mut converter = RomajiConverter::new();
    let mut result = String::new();
    for piece in pieces {
        match piece {
            Piece::Symbol(output) => result.push_str(output),
            Piece::Romaji(part) => {
                for ch in part.chars() {
                    result.extend(converter.feed(ch));
                }
                result.extend(converter.flush());
            }
        }
    }
    result
}

/// Builds the full romaji rule table
fn build_romaji_rules() -> Vec<RomajiRule> {
    let mut rules = Vec::new();

    /// Helper macro that adds one rule
    macro_rules! rule {
        ($input:expr, $output:expr) => {
            rules.push(RomajiRule {
                input: $input.to_string(),
                output: $output.to_string(),
                remaining: String::new(),
            });
        };
        ($input:expr, $output:expr, $remaining:expr) => {
            rules.push(RomajiRule {
                input: $input.to_string(),
                output: $output.to_string(),
                remaining: $remaining.to_string(),
            });
        };
    }

    // === Vowels ===
    rule!("a", "あ");
    rule!("i", "い");
    rule!("u", "う");
    rule!("e", "え");
    rule!("o", "お");

    // === KA row ===
    rule!("ka", "か");
    rule!("ki", "き");
    rule!("ku", "く");
    rule!("ke", "け");
    rule!("ko", "こ");

    // === SA row ===
    rule!("sa", "さ");
    rule!("si", "し");
    rule!("shi", "し");
    rule!("su", "す");
    rule!("se", "せ");
    rule!("so", "そ");

    // === TA row ===
    rule!("ta", "た");
    rule!("ti", "ち");
    rule!("chi", "ち");
    rule!("tu", "つ");
    rule!("tsu", "つ");
    rule!("te", "て");
    rule!("to", "と");

    // === NA row ===
    rule!("na", "な");
    rule!("ni", "に");
    rule!("nu", "ぬ");
    rule!("ne", "ね");
    rule!("no", "の");

    // === HA row ===
    rule!("ha", "は");
    rule!("hi", "ひ");
    rule!("hu", "ふ");
    rule!("fu", "ふ");
    rule!("he", "へ");
    rule!("ho", "ほ");

    // === MA row ===
    rule!("ma", "ま");
    rule!("mi", "み");
    rule!("mu", "む");
    rule!("me", "め");
    rule!("mo", "も");

    // === YA row ===
    rule!("ya", "や");
    rule!("yu", "ゆ");
    rule!("yo", "よ");

    // === RA row ===
    rule!("ra", "ら");
    rule!("ri", "り");
    rule!("ru", "る");
    rule!("re", "れ");
    rule!("ro", "ろ");

    // === WA row ===
    rule!("wa", "わ");
    // Changed in v1.4 from the old wi/we kana (D-206): wi and we now give the
    // usual u + small i/e. The old kana are typed with yi, wyi and wye.
    rule!("wi", "うぃ");
    rule!("we", "うぇ");
    rule!("wo", "を");

    // === N ===
    rule!("nn", "ん");

    // === Voiced: GA row ===
    rule!("ga", "が");
    rule!("gi", "ぎ");
    rule!("gu", "ぐ");
    rule!("ge", "げ");
    rule!("go", "ご");

    // === Voiced: ZA row ===
    rule!("za", "ざ");
    rule!("zi", "じ");
    rule!("ji", "じ");
    rule!("zu", "ず");
    rule!("ze", "ぜ");
    rule!("zo", "ぞ");

    // === Voiced: DA row ===
    rule!("da", "だ");
    rule!("di", "ぢ");
    rule!("du", "づ");
    rule!("de", "で");
    rule!("do", "ど");

    // === Voiced: BA row ===
    rule!("ba", "ば");
    rule!("bi", "び");
    rule!("bu", "ぶ");
    rule!("be", "べ");
    rule!("bo", "ぼ");

    // === Semi-voiced: PA row ===
    rule!("pa", "ぱ");
    rule!("pi", "ぴ");
    rule!("pu", "ぷ");
    rule!("pe", "ぺ");
    rule!("po", "ぽ");

    // === Youon: KYA row ===
    rule!("kya", "きゃ");
    rule!("kyu", "きゅ");
    rule!("kyo", "きょ");

    // === Youon: SHA row ===
    rule!("sha", "しゃ");
    rule!("shu", "しゅ");
    rule!("sho", "しょ");
    rule!("sya", "しゃ");
    rule!("syu", "しゅ");
    rule!("syo", "しょ");

    // === Youon: CHA row ===
    rule!("cha", "ちゃ");
    rule!("chu", "ちゅ");
    rule!("cho", "ちょ");
    rule!("tya", "ちゃ");
    rule!("tyu", "ちゅ");
    rule!("tyo", "ちょ");

    // === Youon: JA row ===
    rule!("ja", "じゃ");
    rule!("ju", "じゅ");
    rule!("jo", "じょ");
    rule!("jya", "じゃ");
    rule!("jyu", "じゅ");
    rule!("jyo", "じょ");
    rule!("zya", "じゃ");
    rule!("zyu", "じゅ");
    rule!("zyo", "じょ");

    // === Youon: NYA row ===
    rule!("nya", "にゃ");
    rule!("nyu", "にゅ");
    rule!("nyo", "にょ");

    // === Youon: HYA row ===
    rule!("hya", "ひゃ");
    rule!("hyu", "ひゅ");
    rule!("hyo", "ひょ");

    // === Youon: MYA row ===
    rule!("mya", "みゃ");
    rule!("myu", "みゅ");
    rule!("myo", "みょ");

    // === Youon: RYA row ===
    rule!("rya", "りゃ");
    rule!("ryu", "りゅ");
    rule!("ryo", "りょ");

    // === Youon: GYA row ===
    rule!("gya", "ぎゃ");
    rule!("gyu", "ぎゅ");
    rule!("gyo", "ぎょ");

    // === Youon: BYA row ===
    rule!("bya", "びゃ");
    rule!("byu", "びゅ");
    rule!("byo", "びょ");

    // === Youon: PYA row ===
    rule!("pya", "ぴゃ");
    rule!("pyu", "ぴゅ");
    rule!("pyo", "ぴょ");

    // === Youon: -ye (D-205, ROMA-01) ===
    rule!("che", "ちぇ");
    rule!("tye", "ちぇ");
    rule!("she", "しぇ");
    rule!("sye", "しぇ");
    rule!("je", "じぇ");
    rule!("jye", "じぇ");
    rule!("zye", "じぇ");
    rule!("dye", "ぢぇ");
    rule!("kye", "きぇ");
    rule!("gye", "ぎぇ");
    rule!("nye", "にぇ");
    rule!("hye", "ひぇ");
    rule!("bye", "びぇ");
    rule!("pye", "ぴぇ");
    rule!("mye", "みぇ");
    rule!("rye", "りぇ");

    // === Youon: -yi (D-205, ROMA-04) ===
    rule!("kyi", "きぃ");
    rule!("gyi", "ぎぃ");
    rule!("syi", "しぃ");
    rule!("zyi", "じぃ");
    rule!("jyi", "じぃ");
    rule!("tyi", "ちぃ");
    rule!("dyi", "ぢぃ");
    rule!("nyi", "にぃ");
    rule!("hyi", "ひぃ");
    rule!("byi", "びぃ");
    rule!("pyi", "ぴぃ");
    rule!("myi", "みぃ");
    rule!("ryi", "りぃ");

    // === W row extensions (D-205, ROMA-03) ===
    // yi, wyi and wye are the new spellings of the old wi/we kana (D-206).
    rule!("whi", "うぃ");
    rule!("whe", "うぇ");
    rule!("who", "うぉ");
    rule!("yi", "ゐ");
    rule!("wyi", "ゐ");
    rule!("wye", "ゑ");

    // === V row: U+3046 U+309B, the spacing voiced sound mark after u (D-207) ===
    // Never U+3094 or U+3099: the master dictionary headings use U+3046 U+309B.
    // The outputs are written as escapes because the three forms look alike.
    rule!("vu", "\u{3046}\u{309B}");
    rule!("va", "\u{3046}\u{309B}\u{3041}");
    rule!("vi", "\u{3046}\u{309B}\u{3043}");
    rule!("ve", "\u{3046}\u{309B}\u{3047}");
    rule!("vo", "\u{3046}\u{309B}\u{3049}");
    // vyi (D-213, ROMA-09): without it yi (-> ゐ, D-205) matched on its own and
    // left a bare v in front.
    rule!("vyi", "\u{3046}\u{309B}\u{3043}");

    // === Small kana (x/l prefix) ===
    rule!("xa", "ぁ");
    rule!("xi", "ぃ");
    rule!("xu", "ぅ");
    rule!("xe", "ぇ");
    rule!("xo", "ぉ");
    rule!("la", "ぁ");
    rule!("li", "ぃ");
    rule!("lu", "ぅ");
    rule!("le", "ぇ");
    rule!("lo", "ぉ");
    rule!("xya", "ゃ");
    rule!("xyu", "ゅ");
    rule!("xyo", "ょ");
    // xyi (D-213, ROMA-09): without it yi (-> ゐ, D-205) matched on its own.
    rule!("xyi", "ぃ");
    rule!("xtu", "っ");
    rule!("ltu", "っ");
    rule!("xtsu", "っ");
    rule!("ltsu", "っ");
    rule!("xwa", "ゎ");
    rule!("lya", "ゃ");
    rule!("lyu", "ゅ");
    rule!("lyo", "ょ");
    // lyi (D-213, ROMA-09): without it yi (-> ゐ, D-205) matched on its own.
    rule!("lyi", "ぃ");
    rule!("lwa", "ゎ");

    // === Special combinations ===
    rule!("fa", "ふぁ");
    rule!("fi", "ふぃ");
    rule!("fe", "ふぇ");
    rule!("fo", "ふぉ");

    rule!("dya", "ぢゃ");
    rule!("dyu", "ぢゅ");
    rule!("dyo", "ぢょ");

    rule!("thi", "てぃ");
    rule!("dhi", "でぃ");
    // thu and dhu follow ddskk, libskk and Mozc rather than upstream's
    // te/de + small u (R1 (b)).
    rule!("thu", "てゅ");
    rule!("dhu", "でゅ");

    // === Symbols ===
    rule!("-", "ー");

    rules
}

/// The symbol rules: the symbols of SKK's kana mode, typed as a part of the romaji
///
/// They follow ddskk's `skk-rom-kana-base-rule-list` (`z` + a key and the
/// single symbols), plus `c` + a digit for the circled numbers (SKKFEP's "丸数"
/// setting). What differs from ddskk is on purpose: `z,` is the middle dot (`z/`
/// is not a rule, as `/` is always the separator) and `..` is the two-dot leader,
/// `...` and `!` are rules, and `z;`, `zL`, `z` + Space and `z0` are not.
/// `(` `)` `{` `}` `*` have no kana in ddskk and are inserted as typed, so here
/// they convert to themselves.
///
/// The rules are kept apart from the romaji table (`split_symbols`), so that a
/// symbol never takes part in a sokuon (`zz.` is not `っ…`). They are matched in
/// lowercase only (`Z.` is not a rule), the longest first.
pub(crate) const SYMBOL_RULES: [(&str, &str); 42] = [
    ("...", "\u{2026}"), // …
    ("..", "\u{2025}"),  // ‥
    (".", "。"),
    (",", "、"),
    ("?", "？"),
    ("!", "！"),
    (":", "："),
    (";", "；"),
    ("[", "「"),
    ("]", "」"),
    ("(", "("),
    (")", ")"),
    ("{", "{"),
    ("}", "}"),
    ("*", "*"),
    ("z,", "・"),
    ("z.", "\u{2026}"), // …
    ("z-", "\u{301C}"), // 〜 (WAVE DASH)
    ("z[", "『"),
    ("z]", "』"),
    ("zh", "←"),
    ("zj", "↓"),
    ("zk", "↑"),
    ("zl", "→"),
    ("z@", "◎"),
    ("z:", "\u{309C}"), // ゜
    ("zn", "ー"),
    ("z(", "（"),
    ("z)", "）"),
    ("z{", "【"),
    ("z}", "】"),
    ("z*", "※"),
    ("c1", "①"),
    ("c2", "②"),
    ("c3", "③"),
    ("c4", "④"),
    ("c5", "⑤"),
    ("c6", "⑥"),
    ("c7", "⑦"),
    ("c8", "⑧"),
    ("c9", "⑨"),
    ("c0", "⑩"),
];

/// A part of an input: romaji, or the output of one symbol rule
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Piece<'a> {
    /// The romaji between two symbols (never empty)
    Romaji(&'a str),
    /// What a symbol rule gives
    Symbol(&'static str),
}

/// Splits `input` into its symbols and the romaji between them
fn split_symbols(input: &str) -> Vec<Piece<'_>> {
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut at = 0;
    while let Some(ch) = input[at..].chars().next() {
        let rule = SYMBOL_RULES
            .iter()
            .filter(|(rule, _)| input[at..].starts_with(rule))
            .max_by_key(|(rule, _)| rule.len());
        match rule {
            Some((rule, output)) => {
                if start < at {
                    pieces.push(Piece::Romaji(&input[start..at]));
                }
                pieces.push(Piece::Symbol(output));
                at += rule.len();
                start = at;
            }
            None => at += ch.len_utf8(),
        }
    }
    if start < at {
        pieces.push(Piece::Romaji(&input[start..]));
    }
    pieces
}

/// The symbols `input` converts to when it is made of symbol rules only
///
/// `None` when there is anything else in it, and for empty input.
pub fn symbols_only(input: &str) -> Option<String> {
    let pieces = split_symbols(input);
    if pieces.is_empty() {
        return None;
    }
    pieces
        .iter()
        .map(|piece| match piece {
            Piece::Symbol(output) => Some(*output),
            Piece::Romaji(_) => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper that converts a whole string with the production conversion (D-216)
    fn convert(input: &str) -> String {
        romaji_to_kana(input)
    }

    // The 151 rules of the v1.3 table (commit 087c7a0), generated from the source
    // rather than written by hand. For that table convert(input) equals the rule
    // output for every entry, so this is the pre-change convert() snapshot (D-210).
    const LEGACY_RULES: [(&str, &str); 151] = [
        ("a", "あ"),
        ("i", "い"),
        ("u", "う"),
        ("e", "え"),
        ("o", "お"),
        ("ka", "か"),
        ("ki", "き"),
        ("ku", "く"),
        ("ke", "け"),
        ("ko", "こ"),
        ("sa", "さ"),
        ("si", "し"),
        ("shi", "し"),
        ("su", "す"),
        ("se", "せ"),
        ("so", "そ"),
        ("ta", "た"),
        ("ti", "ち"),
        ("chi", "ち"),
        ("tu", "つ"),
        ("tsu", "つ"),
        ("te", "て"),
        ("to", "と"),
        ("na", "な"),
        ("ni", "に"),
        ("nu", "ぬ"),
        ("ne", "ね"),
        ("no", "の"),
        ("ha", "は"),
        ("hi", "ひ"),
        ("hu", "ふ"),
        ("fu", "ふ"),
        ("he", "へ"),
        ("ho", "ほ"),
        ("ma", "ま"),
        ("mi", "み"),
        ("mu", "む"),
        ("me", "め"),
        ("mo", "も"),
        ("ya", "や"),
        ("yu", "ゆ"),
        ("yo", "よ"),
        ("ra", "ら"),
        ("ri", "り"),
        ("ru", "る"),
        ("re", "れ"),
        ("ro", "ろ"),
        ("wa", "わ"),
        ("wi", "ゐ"),
        ("we", "ゑ"),
        ("wo", "を"),
        ("nn", "ん"),
        ("ga", "が"),
        ("gi", "ぎ"),
        ("gu", "ぐ"),
        ("ge", "げ"),
        ("go", "ご"),
        ("za", "ざ"),
        ("zi", "じ"),
        ("ji", "じ"),
        ("zu", "ず"),
        ("ze", "ぜ"),
        ("zo", "ぞ"),
        ("da", "だ"),
        ("di", "ぢ"),
        ("du", "づ"),
        ("de", "で"),
        ("do", "ど"),
        ("ba", "ば"),
        ("bi", "び"),
        ("bu", "ぶ"),
        ("be", "べ"),
        ("bo", "ぼ"),
        ("pa", "ぱ"),
        ("pi", "ぴ"),
        ("pu", "ぷ"),
        ("pe", "ぺ"),
        ("po", "ぽ"),
        ("kya", "きゃ"),
        ("kyu", "きゅ"),
        ("kyo", "きょ"),
        ("sha", "しゃ"),
        ("shu", "しゅ"),
        ("sho", "しょ"),
        ("sya", "しゃ"),
        ("syu", "しゅ"),
        ("syo", "しょ"),
        ("cha", "ちゃ"),
        ("chu", "ちゅ"),
        ("cho", "ちょ"),
        ("tya", "ちゃ"),
        ("tyu", "ちゅ"),
        ("tyo", "ちょ"),
        ("ja", "じゃ"),
        ("ju", "じゅ"),
        ("jo", "じょ"),
        ("jya", "じゃ"),
        ("jyu", "じゅ"),
        ("jyo", "じょ"),
        ("zya", "じゃ"),
        ("zyu", "じゅ"),
        ("zyo", "じょ"),
        ("nya", "にゃ"),
        ("nyu", "にゅ"),
        ("nyo", "にょ"),
        ("hya", "ひゃ"),
        ("hyu", "ひゅ"),
        ("hyo", "ひょ"),
        ("mya", "みゃ"),
        ("myu", "みゅ"),
        ("myo", "みょ"),
        ("rya", "りゃ"),
        ("ryu", "りゅ"),
        ("ryo", "りょ"),
        ("gya", "ぎゃ"),
        ("gyu", "ぎゅ"),
        ("gyo", "ぎょ"),
        ("bya", "びゃ"),
        ("byu", "びゅ"),
        ("byo", "びょ"),
        ("pya", "ぴゃ"),
        ("pyu", "ぴゅ"),
        ("pyo", "ぴょ"),
        ("xa", "ぁ"),
        ("xi", "ぃ"),
        ("xu", "ぅ"),
        ("xe", "ぇ"),
        ("xo", "ぉ"),
        ("la", "ぁ"),
        ("li", "ぃ"),
        ("lu", "ぅ"),
        ("le", "ぇ"),
        ("lo", "ぉ"),
        ("xya", "ゃ"),
        ("xyu", "ゅ"),
        ("xyo", "ょ"),
        ("xtu", "っ"),
        ("ltu", "っ"),
        ("xtsu", "っ"),
        ("ltsu", "っ"),
        ("xwa", "ゎ"),
        ("fa", "ふぁ"),
        ("fi", "ふぃ"),
        ("fe", "ふぇ"),
        ("fo", "ふぉ"),
        ("dya", "ぢゃ"),
        ("dyu", "ぢゅ"),
        ("dyo", "ぢょ"),
        ("thi", "てぃ"),
        ("dhi", "でぃ"),
        ("-", "ー"),
    ];

    // Inputs whose output a later decision changed on purpose. Every input here
    // must also be in LEGACY_RULES. D-206: wi and we move from the old wyi/wye
    // kana to the usual u + small i/e; the old kana are typed with yi, wyi and wye.
    const CHANGED_RULES: [(&str, &str); 2] = [("wi", "うぃ"), ("we", "うぇ")];

    #[test]
    fn a_consonant_doubled_across_the_okurigana_boundary_is_a_sokuon_of_the_stem() {
        for (input, at, stem, okuri) in [
            ("NesSuru", 3, "ねっ", "する"),
            ("NesSita", 3, "ねっ", "した"),
            ("NekKo", 3, "ねっ", "こ"),
            ("MotTe", 3, "もっ", "て"),
            // The capital on the first letter keeps the sokuon in the okurigana.
            ("NeSsuru", 2, "ね", "っする"),
            ("KaTta", 2, "か", "った"),
            // `nn` is ん, and different letters or vowels are no sokuon.
            ("KanNa", 3, "かん", "な"),
            ("kanJi", 3, "かん", "じ"),
            ("KaAi", 2, "か", "あい"),
            // A symbol rule after the okurigana still applies.
            ("NesSuru.", 3, "ねっ", "する。"),
        ] {
            assert_eq!(
                stem_and_okuri_to_kana(input, at),
                (stem.to_string(), okuri.to_string()),
                "input={input:?}"
            );
        }
    }

    #[test]
    fn is_strictly_convertible_boundary_cases() {
        // D-26: the strict decision of whether the whole buffer is convertible
        // through the romaji table. Unlike try_convert (which passes unknown
        // characters through), a single non-matching character returns false.
        for (input, expected) in [
            ("nihongodesu", true),
            ("kanji", true),
            ("kon", true),          // a lone trailing "n" is allowed (flush emits "ん")
            ("kka", true),          // sokuon
            ("nihongodesu.", true), // a symbol rule
            (".", true),
            ("nihongodesu@", false),
            ("2023", false), // digits are not in the romaji table
        ] {
            assert_eq!(
                is_strictly_convertible(input),
                expected,
                "input={:?}",
                input
            );
        }
    }

    #[test]
    fn romaji_ending_tells_complete_pending_and_dead() {
        use RomajiEnding::{Complete, Dead, Pending};
        for (input, expected) in [
            ("", Complete),
            ("kore", Complete),
            ("kon", Complete), // a trailing "n" becomes "ん"
            ("Kanji", Complete),
            ("koreh", Pending),
            ("ky", Pending),
            ("itt", Pending), // the sokuon is out, the "t" waits for its vowel
            ("kaK", Pending),
            ("the", Dead),
            ("nihonog", Pending), // "g" may still become "ga"
            ("nihongp", Dead),
            ("2023", Dead),
            ("kore.", Complete), // a symbol rule
            ("3.14", Dead),
            ("k.", Dead), // a consonant cannot wait across a symbol
            ("kore.k", Pending),
            ("korez", Pending),
        ] {
            assert_eq!(romaji_ending(input), expected, "input={:?}", input);
            assert_eq!(
                is_strictly_convertible(input),
                expected == Complete,
                "input={:?}",
                input
            );
        }
    }

    #[test]
    fn complete_prefix_drops_the_pending_tail() {
        for (input, expected) in [
            ("koreh", Some("kore")),
            ("korehaar", Some("korehaa")),
            ("itt", Some("i")),
            ("kank", Some("kan")),
            ("ky", Some("")),
            ("Sh", Some("")),
            ("kaK", Some("ka")),
            ("kore", None),
            ("the", None),
        ] {
            assert_eq!(complete_prefix(input), expected, "input={:?}", input);
        }
    }

    // Every symbol rule, written out here rather than read from SYMBOL_RULES so
    // that a changed rule is caught.
    const EXPECTED_SYMBOL_RULES: [(&str, &str); 42] = [
        ("...", "…"),
        ("..", "‥"),
        (".", "。"),
        (",", "、"),
        ("?", "？"),
        ("!", "！"),
        (":", "："),
        (";", "；"),
        ("[", "「"),
        ("]", "」"),
        ("(", "("),
        (")", ")"),
        ("{", "{"),
        ("}", "}"),
        ("*", "*"),
        ("z,", "・"),
        ("z.", "…"),
        ("z-", "〜"),
        ("z[", "『"),
        ("z]", "』"),
        ("zh", "←"),
        ("zj", "↓"),
        ("zk", "↑"),
        ("zl", "→"),
        ("z@", "◎"),
        ("z:", "゜"),
        ("zn", "ー"),
        ("z(", "（"),
        ("z)", "）"),
        ("z{", "【"),
        ("z}", "】"),
        ("z*", "※"),
        ("c1", "①"),
        ("c2", "②"),
        ("c3", "③"),
        ("c4", "④"),
        ("c5", "⑤"),
        ("c6", "⑥"),
        ("c7", "⑦"),
        ("c8", "⑧"),
        ("c9", "⑨"),
        ("c0", "⑩"),
    ];

    #[test]
    fn every_symbol_rule_converts_alone_repeated_and_inside_kana() {
        assert_eq!(SYMBOL_RULES.len(), EXPECTED_SYMBOL_RULES.len());
        for (input, symbol) in EXPECTED_SYMBOL_RULES {
            assert_eq!(convert(input), symbol, "input={:?}", input);
            assert_eq!(symbols_only(input).as_deref(), Some(symbol), "{:?}", input);
            // The romaji table itself is untouched.
            assert!(!RomajiConverter::new().rule_map.contains_key(input));
            // The dots run together when repeated (`..` twice is `...` and `.`).
            if !input.starts_with('.') {
                assert_eq!(convert(&input.repeat(2)), symbol.repeat(2), "{:?}", input);
            }
            let inside = format!("so{}ka", input);
            assert_eq!(convert(&inside), format!("そ{}か", symbol), "{:?}", inside);
            assert!(is_strictly_convertible(&inside), "{:?}", inside);
            assert_eq!(symbols_only(&inside), None, "{:?}", inside);
        }
    }

    #[test]
    fn symbols_join_the_kana_around_them() {
        for (input, expected) in [
            ("desu.", "です。"),
            ("matte...", "まって…"),
            ("....", "…。"),
            ("soudesuz.z.", "そうです……"),
            ("jonz,sumisu", "じょん・すみす"),
            ("[ka]", "「か」"),
            ("soudesu(warai)", "そうです(わらい)"),
            ("soudesuz(waraiz)", "そうです（わらい）"),
            ("hon.", "ほん。"), // a trailing n before a symbol
            ("honz.", "ほん…"),
            ("n'.", "ん。"),
            ("sec1", "せ①"),
            ("i.e.", "い。え。"),
        ] {
            assert_eq!(convert(input), expected, "input={:?}", input);
            assert!(is_strictly_convertible(input), "input={:?}", input);
        }
    }

    #[test]
    fn symbols_stay_as_typed_when_the_input_does_not_all_convert() {
        for (input, expected) in [
            ("mr.", "mr."),
            ("3.14", "3.14"),
            ("e.g.", "え.g."),
            ("k.", "k."),
            ("zz.", "っz."), // no sokuon before a symbol: `z` + `z.`
            ("xz.", "xz."),
            ("z/", "z/"), // `/` is the separator
            ("z;", "z;"),
        ] {
            assert_eq!(convert(input), expected, "input={:?}", input);
            assert!(!is_strictly_convertible(input), "input={:?}", input);
            assert_eq!(symbols_only(input), None, "input={:?}", input);
        }
    }

    #[test]
    fn symbol_rules_are_lowercase_only_and_leave_some_keys_out() {
        // zL (an uppercase letter decides the conversion type), z + Space and z1
        // to z0 are left out, as are the uppercase spellings.
        for input in [
            "Z.", "zK", "C1", "z", "c", "-", "", "zL", "z ", "z1", "z2", "z3", "z4", "z5", "z6",
            "z7", "z8", "z9", "z0",
        ] {
            assert_eq!(symbols_only(input), None, "input={:?}", input);
        }
        assert_eq!(convert("Z."), "z.");
        assert_eq!(convert("C1"), "c1");
    }

    #[test]
    fn convert_turns_a_hyphen_into_the_long_vowel_mark() {
        // 02-01: pins that `-` (part of the character key set of D-20) converts to
        // the long vowel mark `ー` through `rule!("-", "ー")`. `ra` -> `ら`,
        // `-` -> `ー`, `men` -> `めん` (flush emits `ん` for the lone trailing `n`)
        // gives `らーめん`.
        assert_eq!(convert("ra-men"), "らーめん");
    }

    #[test]
    fn test_basic_vowels() {
        // Basic vowel conversion.
        assert_eq!(convert("a"), "あ");
        assert_eq!(convert("i"), "い");
        assert_eq!(convert("u"), "う");
        assert_eq!(convert("e"), "え");
        assert_eq!(convert("o"), "お");
    }

    #[test]
    fn test_basic_hiragana() {
        // Basic hiragana conversion.
        assert_eq!(convert("ka"), "か");
        assert_eq!(convert("ki"), "き");
        assert_eq!(convert("ku"), "く");
        assert_eq!(convert("ke"), "け");
        assert_eq!(convert("ko"), "こ");
    }

    #[test]
    fn test_shi_chi_tsu() {
        // Multiple spellings of shi, chi and tsu.
        assert_eq!(convert("shi"), "し");
        assert_eq!(convert("si"), "し");
        assert_eq!(convert("chi"), "ち");
        assert_eq!(convert("ti"), "ち");
        assert_eq!(convert("tsu"), "つ");
        assert_eq!(convert("tu"), "つ");
    }

    #[test]
    fn test_sokuon() {
        // Sokuon (っ): a repeated consonant.
        assert_eq!(convert("kka"), "っか");
        assert_eq!(convert("tta"), "った");
        assert_eq!(convert("ssa"), "っさ");
        assert_eq!(convert("ppa"), "っぱ");
    }

    #[test]
    fn test_n_handling() {
        // Handling of "ん".
        assert_eq!(convert("nn"), "ん");
        assert_eq!(convert("n'"), "ん");
        assert_eq!(convert("na"), "な");
        assert_eq!(convert("ni"), "に");
    }

    #[test]
    fn test_n_before_consonant() {
        // An "n" before a consonant becomes "ん".
        assert_eq!(convert("nka"), "んか");
        assert_eq!(convert("nta"), "んた");
        assert_eq!(convert("nda"), "んだ");
    }

    #[test]
    fn test_combination_kana() {
        // Youon.
        assert_eq!(convert("kya"), "きゃ");
        assert_eq!(convert("kyu"), "きゅ");
        assert_eq!(convert("kyo"), "きょ");
        assert_eq!(convert("sha"), "しゃ");
        assert_eq!(convert("shu"), "しゅ");
        assert_eq!(convert("sho"), "しょ");
        assert_eq!(convert("cha"), "ちゃ");
        assert_eq!(convert("chu"), "ちゅ");
        assert_eq!(convert("cho"), "ちょ");
        assert_eq!(convert("ja"), "じゃ");
        assert_eq!(convert("ju"), "じゅ");
        assert_eq!(convert("jo"), "じょ");
    }

    #[test]
    fn test_small_kana() {
        // Small kana.
        assert_eq!(convert("xa"), "ぁ");
        assert_eq!(convert("xi"), "ぃ");
        assert_eq!(convert("xu"), "ぅ");
        assert_eq!(convert("xe"), "ぇ");
        assert_eq!(convert("xo"), "ぉ");
        assert_eq!(convert("xtu"), "っ");
        assert_eq!(convert("ltu"), "っ");
        assert_eq!(convert("xya"), "ゃ");
        assert_eq!(convert("xyu"), "ゅ");
        assert_eq!(convert("xyo"), "ょ");
    }

    #[test]
    fn test_voiced_kana() {
        // Voiced kana.
        assert_eq!(convert("ga"), "が");
        assert_eq!(convert("za"), "ざ");
        assert_eq!(convert("da"), "だ");
        assert_eq!(convert("ba"), "ば");
        assert_eq!(convert("pa"), "ぱ");
    }

    #[test]
    fn test_long_string() {
        // Continuous conversion of a long string.
        assert_eq!(convert("konnnichiha"), "こんにちは");
        assert_eq!(convert("toukyou"), "とうきょう");
        assert_eq!(convert("gakkou"), "がっこう");
    }

    #[test]
    fn test_n_flush() {
        // A lone "n" becomes "ん" on flush.
        let mut converter = RomajiConverter::new();
        let fed: Vec<String> = converter.feed('n');
        assert!(fed.is_empty()); // no output yet
        let flushed = converter.flush();
        assert_eq!(flushed, vec!["ん".to_string()]);
    }

    #[test]
    fn test_buffer() {
        // Buffer state.
        let mut converter = RomajiConverter::new();
        assert_eq!(converter.buffer(), "");
        converter.feed('k');
        assert_eq!(converter.buffer(), "k");
        converter.feed('a');
        assert_eq!(converter.buffer(), ""); // "ka" -> "か" was emitted and the buffer cleared
    }

    #[test]
    fn test_reset() {
        // Reset.
        let mut converter = RomajiConverter::new();
        converter.feed('k');
        assert_eq!(converter.buffer(), "k");
        converter.reset();
        assert_eq!(converter.buffer(), "");
    }

    #[test]
    fn test_uppercase_lowered() {
        // Uppercase input is normalized to lowercase.
        assert_eq!(convert("KA"), "か");
        assert_eq!(convert("Ka"), "か");
    }

    #[test]
    fn test_chouon() {
        // The long vowel mark.
        assert_eq!(convert("-"), "ー");
    }

    #[test]
    fn test_nya_nyu_nyo() {
        // The NYA row (checks that "n" + "y" is handled correctly).
        assert_eq!(convert("nya"), "にゃ");
        assert_eq!(convert("nyu"), "にゅ");
        assert_eq!(convert("nyo"), "にょ");
    }

    #[test]
    fn test_fu_hu() {
        // Multiple spellings of fu.
        assert_eq!(convert("fu"), "ふ");
        assert_eq!(convert("hu"), "ふ");
    }

    #[test]
    fn legacy_rules_keep_their_outputs_except_wi_and_we() {
        // D-210: every rule of the v1.3 table still converts the same way, apart
        // from the inputs listed in CHANGED_RULES. The list cannot grow silently:
        // each of its inputs must be a legacy input.
        for (input, _) in CHANGED_RULES {
            assert!(
                LEGACY_RULES
                    .iter()
                    .any(|(legacy_input, _)| *legacy_input == input),
                "CHANGED_RULES input is not a legacy input: {:?}",
                input
            );
        }
        for (input, legacy) in LEGACY_RULES {
            let expected = CHANGED_RULES
                .iter()
                .find(|(changed_input, _)| *changed_input == input)
                .map_or(legacy, |(_, changed)| *changed);
            assert_eq!(convert(input), expected, "input={:?}", input);
            assert!(
                is_strictly_convertible(input),
                "legacy input must stay strictly convertible: input={:?}",
                input
            );
        }
    }

    #[test]
    fn every_rule_input_is_unique_so_rule_map_never_drops_a_rule() {
        let conv = RomajiConverter::new();
        assert_eq!(
            conv.rule_map.len(),
            conv.rules.len(),
            "rule_map is built with HashMap::insert, so a duplicated input would \
             silently drop the earlier rule (D-209)"
        );
        // 151 (v1.3 table) + 46 (D-205): 16 -ye, 13 -yi, 6 W row (whi whe who yi
        // wyi wye), 5 V row, 4 small kana (lya lyu lyo lwa), 2 (thu dhu)
        // + 3 (D-213: xyi lyi vyi)
        assert_eq!(conv.rules.len(), 200);
    }

    #[test]
    fn v_row_outputs_use_u3046_u309b_and_never_u3094_or_u3099() {
        // D-207: the hiragana form is u (U+3046) + the spacing voiced mark (U+309B).
        assert_eq!(convert("vu"), "\u{3046}\u{309B}");
        assert_eq!(convert("va"), "\u{3046}\u{309B}\u{3041}");
        assert_eq!(convert("vi"), "\u{3046}\u{309B}\u{3043}");
        assert_eq!(convert("ve"), "\u{3046}\u{309B}\u{3047}");
        assert_eq!(convert("vo"), "\u{3046}\u{309B}\u{3049}");
        for input in ["vu", "va", "vi", "ve", "vo"] {
            let out = convert(input);
            assert!(
                !out.contains('\u{3094}') && !out.contains('\u{3099}'),
                "input={:?} out={:?}",
                input,
                out
            );
            assert!(
                out.starts_with("\u{3046}\u{309B}"),
                "input={:?} out={:?}",
                input,
                out
            );
        }
        // Uppercase input is lowered by feed, so the same rules apply.
        assert_eq!(convert("Va"), convert("va"));
        assert_eq!(convert("Vu"), convert("vu"));
    }

    #[test]
    fn ye_youon_spellings_produce_small_e_youon() {
        // ROMA-01 / D-205: the 16 -ye spellings.
        for (input, expected) in [
            ("che", "ちぇ"),
            ("tye", "ちぇ"),
            ("she", "しぇ"),
            ("sye", "しぇ"),
            ("je", "じぇ"),
            ("jye", "じぇ"),
            ("zye", "じぇ"),
            ("dye", "ぢぇ"),
            ("kye", "きぇ"),
            ("gye", "ぎぇ"),
            ("nye", "にぇ"),
            ("hye", "ひぇ"),
            ("bye", "びぇ"),
            ("pye", "ぴぇ"),
            ("mye", "みぇ"),
            ("rye", "りぇ"),
            // feed lowercases, so a leading capital changes nothing.
            ("Tye", "ちぇ"),
            // "n" followed by "y" must not become "ん" (it is the nye rule).
            ("kanye", "かにぇ"),
        ] {
            assert_eq!(convert(input), expected, "input={:?}", input);
        }
    }

    #[test]
    fn w_series_rules_and_the_new_spellings_of_wi_and_we() {
        // ROMA-03 / D-205 / D-206: wi and we change; the old wi/we kana move to
        // yi, wyi and wye.
        for (input, expected) in [
            ("whi", "うぃ"),
            ("wi", "うぃ"),
            ("whe", "うぇ"),
            ("we", "うぇ"),
            ("who", "うぉ"),
            ("yi", "ゐ"),
            ("wyi", "ゐ"),
            ("wye", "ゑ"),
        ] {
            assert_eq!(convert(input), expected, "input={:?}", input);
        }
    }

    #[test]
    fn yi_series_produces_small_i_youon() {
        // ROMA-04 / D-205: the 13 -yi spellings (tyi and dyi follow ddskk, libskk
        // and Mozc rather than upstream's outliers).
        for (input, expected) in [
            ("kyi", "きぃ"),
            ("gyi", "ぎぃ"),
            ("syi", "しぃ"),
            ("zyi", "じぃ"),
            ("jyi", "じぃ"),
            ("tyi", "ちぃ"),
            ("dyi", "ぢぃ"),
            ("nyi", "にぃ"),
            ("hyi", "ひぃ"),
            ("byi", "びぃ"),
            ("pyi", "ぴぃ"),
            ("myi", "みぃ"),
            ("ryi", "りぃ"),
        ] {
            assert_eq!(convert(input), expected, "input={:?}", input);
        }
    }

    #[test]
    fn thu_dhu_produce_teyu_and_deyu() {
        // ROMA-04 / D-205: follows ddskk, libskk and Mozc rather than upstream's
        // te + small u and de + small u.
        assert_eq!(convert("thu"), "てゅ");
        assert_eq!(convert("dhu"), "でゅ");
    }

    #[test]
    fn l_small_lya_lyu_lyo_lwa_produce_small_kana() {
        // ROMA-05 / D-205.
        assert_eq!(convert("lya"), "ゃ");
        assert_eq!(convert("lyu"), "ゅ");
        assert_eq!(convert("lyo"), "ょ");
        assert_eq!(convert("lwa"), "ゎ");
    }

    #[test]
    fn sokuon_reaches_the_new_rules_through_the_generic_rule() {
        // D-208: no sokuon-specific rule rows; the repeated-consonant handling in
        // try_convert already turns the first letter into a small tsu.
        for (input, expected) in [
            ("ttye", "っちぇ"),
            ("jje", "っじぇ"),
            ("vva", "っ\u{3046}\u{309B}\u{3041}"),
            ("wwhe", "っうぇ"),
            ("ccha", "っちゃ"),
            ("ddyu", "っぢゅ"),
            // v waits for the next character and comes out as it is on flush.
            ("vv", "っv"),
        ] {
            assert_eq!(convert(input), expected, "input={:?}", input);
        }
    }

    #[test]
    fn rules_left_out_keep_their_current_output() {
        // D-208 / D-209 / D-214 / ROMA-06 / ROMA-F1: spellings that are deliberately not
        // added keep today's output. dyu stays ぢゅ (no duplicate rule).
        for (input, expected) in [
            ("dyu", "ぢゅ"),
            ("dya", "ぢゃ"),
            ("dyo", "ぢょ"),
            ("ca", "cあ"),
            ("ce", "cえ"),
            ("ci", "cい"),
            ("cye", "cyえ"),
            ("wha", "wは"),
            ("whu", "wふ"),
            ("ye", "yえ"),
            ("wo", "を"),
            ("thi", "てぃ"),
            ("dhi", "でぃ"),
            ("tha", "tは"),
            ("xwa", "ゎ"),
            ("nnye", "んyえ"),
            ("n'ye", "んyえ"),
            // D-214: same-kind spellings that got no rule; yi (ゐ) matches on its own
            // after the pass-through letter. Carried over to ROMA-F: change these
            // expectations when one of them is fixed.
            ("fyi", "fゐ"),
            ("cyi", "cゐ"),
            ("qyi", "qゐ"),
        ] {
            assert_eq!(convert(input), expected, "input={:?}", input);
        }
    }

    #[test]
    fn words_spelled_with_the_new_rules_convert_as_intended() {
        // D-210: the prefix match widens with the new rules, so some English words
        // now convert (D-212 accepts this; the half-width alphabet stays
        // selectable). vim still ends in a bare m and is not strictly convertible.
        for (input, expected) in [
            ("java", "じゃ\u{3046}\u{309B}\u{3041}"),
            ("live", "ぃ\u{3046}\u{309B}\u{3047}"),
            ("video", "\u{3046}\u{309B}\u{3043}でお"),
            ("vim", "\u{3046}\u{309B}\u{3043}m"),
            ("wine", "うぃね"),
        ] {
            assert_eq!(convert(input), expected, "input={:?}", input);
        }
        for (input, expected) in [
            ("java", true),
            ("live", true),
            ("video", true),
            ("she", true),
            ("vim", false),
        ] {
            assert_eq!(
                is_strictly_convertible(input),
                expected,
                "input={:?}",
                input
            );
        }
    }

    #[test]
    fn vy_becoming_a_prefix_does_not_change_the_other_vy_inputs() {
        // D-215: vyi makes vy a prefix of a rule; the final output of every other
        // input that starts with vy stays the same. Only the intermediate buffer
        // changes, and production never reads it (14-RESEARCH Pitfall 3).
        for (input, expected) in [
            ("vy", "vy"),
            ("vya", "vや"),
            ("vyu", "vゆ"),
            ("vye", "vyえ"),
            ("vyo", "vよ"),
            ("vyn", "vyん"),
            ("vyk", "vyk"),
            ("vyy", "vっy"),
        ] {
            assert_eq!(convert(input), expected, "input={:?}", input);
        }
    }

    #[test]
    fn xyi_lyi_vyi_have_their_own_rules_so_yi_no_longer_leaks_a_wi_kana() {
        // ROMA-09 / D-213, follows Mozc. Before, x, l and v passed through and the
        // remaining yi became ゐ (D-205).
        for (input, expected) in [
            ("xyi", "ぃ"),
            ("lyi", "ぃ"),
            ("vyi", "\u{3046}\u{309B}\u{3043}"),
            ("Xyi", "ぃ"),
            ("Lyi", "ぃ"),
            ("Vyi", "\u{3046}\u{309B}\u{3043}"),
            ("xyia", "ぃあ"),
            ("vyia", "\u{3046}\u{309B}\u{3043}あ"),
        ] {
            let output = convert(input);
            assert_eq!(output, expected, "input={:?}", input);
            assert!(
                !output.contains(['ゐ', '\u{3094}', '\u{3099}']),
                "input={:?} leaked an old kana or a combining mark",
                input
            );
            assert!(is_strictly_convertible(input), "input={:?}", input);
        }
    }
}

<p align="center"><img src="docs/sekka.svg" width="128" alt="Sekka"></p>

# libsekka

A Japanese kana-kanji conversion library in Rust. It implements the conversion model of
[Sekka](https://github.com/kiyoka/sekka) by Kiyoka Nishiyama and exposes it to input
methods through a C ABI.

The fcitx5 addon lives in
[fcitx5-sekka](https://github.com/YuSabo90002/fcitx5-sekka).

[日本語版 / Japanese version](README.md)

## The Sekka conversion model

The **position of the uppercase letters** in the romaji input decides what kind of
conversion happens, so there is no mode-switching key.

| Input | Conversion | Result |
|---|---|---|
| `kanji` | all lowercase -> stays hiragana | かんじ |
| `Kanji` | leading uppercase -> kanji conversion | 漢字 |
| `kanJi` | inner uppercase -> conversion with okurigana | 感じ |
| `OkonaU` | leading and trailing uppercase -> okurigana marker | 行う |
| `2023` | digits only -> exactly 4 candidates | ２０２３ / 2023 / 二〇二三 / 二千二十三 |
| `2023nen` | leading digits -> words with a number | ２０２３年 / 2023年 / 二千二十三年 / … |
| `Dai3kai` | with an uppercase letter, digits may stand anywhere | 第３回 / 第3回 / 第三回 / … |
| `.` | symbol -> the dictionary's symbol candidates | ． / ・ / 。 / … |

Candidate search has four stages, following upstream:

1. exact match
2. Jaro-Winkler similarity 1.0 (between romaji)
3. SymSpell (edit distance <= 1 between kana)
4. Jaro-Winkler similarity of at least 0.94

That is what lets a typo like `Nihogno` or a Kunrei-shiki spelling like `Konnitiha` still
reach the intended word.

Prefixes and suffixes are looked up under readings marked with `>`, as in SKK dictionaries. A
`>` is kept as part of the romaji and is read as the marker only when you convert. Converting
`chou>` looks up the reading ちょう> (超), and converting `>teki` typed right after a converted
word looks up the reading >てき (的) (`Nihon` → 日本, then `>teki` → 日本的; the prefix or
suffix and the word next to it are separate conversions). Typing the `>` commits the word that
is displayed. Without a conversion, an input containing `>` is committed as the same characters
(`a>b` → a>b). Readings containing `>` are looked up by exact match and the generated
candidates (hiragana, katakana, romaji) only, without fuzzy search. Conversely, an ordinary
conversion without `>` never offers words that exist only under prefix or suffix readings.
Suffixes with okurigana are not supported.

During word registration, the word being registered has a cursor. ← and → move it one
character at a time and Home and End to the start and the end (including the same keys on the
keypad), and input and conversion results are inserted at the cursor. BackSpace deletes the
character before the cursor and Delete the character after it. While romaji is half-typed or
a conversion is in progress, these keys first commit at the cursor what typing the next
character would commit (during reselection, the selected candidate), and then move (Delete
deletes the character after the cursor).

## Structure

- Immutable master dictionary format: a single read-only file, mmapped, sorted by key and
  binary-searched, with a romaji prefix index and a SymSpell delete-variant index bundled in
  (`FORMAT_VERSION = 2`). The whole of SKK-JISYO.L is 175,789 keys / about 36.6 MB.
- User dictionary: backed by sled. It records a dictionary-wide sequence number for the most
  recently selected candidate and puts the most recently selected word first within each
  stage (exact matches, then fuzzy matches) — MRU. Word registration uses the same record.
- No external server is contacted during conversion (there is no equivalent of upstream's
  sekka-server).

## Documentation

- [Installation](docs/install.en.md) — Nix and NixOS, Cachix, Debian and Red Hat packages, releases without a package
- [Building](docs/build.en.md) — building from source and generating a dictionary
- [C ABI](docs/c-abi.en.md) — the functions input methods call
- [Upgrading to 0.5.0](docs/upgrade.en.md) — updating from 0.4.0 or earlier

## License

GPL-3.0-or-later; see [LICENSE](LICENSE).

Parts of this library are ported from upstream Sekka
(<https://github.com/kiyoka/sekka>, master @ `0f73ee9`, retrieved 2026-09-23). Those files
carry Kiyoka Nishiyama's copyright and the upstream source in their SPDX headers.

- `src/kana_romaji.rs` - `emacs/sekka-jarowinkler.el` (the kana -> Hepburn romaji table, transcribed in full)
- `src/fuzzy.rs` - `emacs/sekka-jarowinkler.el`, `emacs/sekka-tests.el`
- `src/roman_index.rs` - `emacs/sekka-jarowinkler.el`, `emacs/sekka-jisyo.el`
- `src/symspell.rs` - `emacs/sekka-symspell.el`
- `src/candidate.rs` - `emacs/sekka-sharp-number.el`, `emacs/sekka-tests.el`
- `src/conversion.rs` - `emacs/sekka-henkan.el`

No code was ported into the other files. Their conversion behaviour takes upstream as a model, but some parts deliberately differ from upstream (for example, the order of candidates within the SymSpell stage since 0.11.0).

The dictionary data (SKK-JISYO.L, <https://github.com/skk-dev/dict>) is GPL-2.0-or-later and
is not included in this repository. Note that the `master-dict.db` produced by
`sekka-dict-tool` is a derivative of it (if you distribute one, follow the license of
SKK-JISYO.L).

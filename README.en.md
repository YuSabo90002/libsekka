<div align="center">

<img src="docs/sekka.svg" width="112" alt="Sekka">

# libsekka

### Japanese input without modes.

[日本語版 / Japanese version](README.md)

<img src="docs/demo.svg" width="760" alt="Typing 猫がPCの上で寝てる。 (the cat is sleeping on the PC) as Neko, ga, PC/no, Ue, de and neTeru., each converted with Ctrl-J">

</div>

A Rust library that gives input methods the conversion of [Sekka](https://github.com/kiyoka/sekka) by
Kiyoka Nishiyama, through a C ABI. To type Japanese with it, pick the repository for your
environment from the table below.

## Sekka repositories

| Repository | For |
|---|---|
| [fcitx5-sekka](https://github.com/YuSabo90002/fcitx5-sekka) | fcitx5 on Linux |
| [ibus-sekka](https://github.com/YuSabo90002/ibus-sekka) | IBus on Linux (GNOME on Ubuntu and Fedora, and others) |
| [windows-sekka](https://github.com/YuSabo90002/windows-sekka) | Windows |
| [libsekka](https://github.com/YuSabo90002/libsekka) | the conversion library the three above use |

## How to type

Type Japanese and English without switching anything, and press Ctrl-J where you want Japanese.

- **No modes.** You never have to check whether Japanese input is on. English such as `PC` goes in as
  you type it.
- **Uppercase makes kanji.** Start a word with an uppercase letter to get kanji. For a word with
  okurigana, make the letter where the okurigana starts uppercase.

  | Keystrokes | Result |
  |---|---|
  | `kanji` Ctrl-J | かんじ |
  | `Kanji` Ctrl-J | 漢字 |
  | `kanJi` Ctrl-J | 感じ |

- **You decide where words end.** Each word is converted on its own, so there are no clause boundaries
  to fix after converting.
- **Typos still find the word.** Typing `Nihogno` gives 日本語.

There is more in [Using Sekka](docs/usage.en.md).

## The Sekka conversion model

The **position of the uppercase letters** in the romaji input decides what kind of
conversion happens.

| Input | Conversion | Result |
|---|---|---|
| `kanji` | all lowercase -> stays hiragana | かんじ |
| `Kanji` | leading uppercase -> kanji conversion | 漢字 |
| `kanJi` | inner uppercase -> conversion with okurigana | 感じ |
| `OkonaU` | leading and trailing uppercase -> okurigana marker | 行う |
| `2023` | digits only -> exactly 4 candidates | ２０２３ / 2023 / 二〇二三 / 二千二十三 |
| `2023nen` | leading digits -> words with a number | ２０２３年 / 2023年 / 二千二十三年 / … |
| `Dai3kai` | with an uppercase letter, digits may stand anywhere | 第３回 / 第3回 / 第三回 / … |
| `desu.` | symbols work like romaji | です。 |

Candidate search has four stages, following upstream:

1. exact match
2. Jaro-Winkler similarity 1.0 (between romaji)
3. SymSpell (edit distance <= 1 between kana)
4. Jaro-Winkler similarity of at least 0.94

That is what lets a typo like `Nihogno` or a Kunrei-shiki spelling like `Konnitiha` still
reach the intended word.

Prefixes and suffixes are looked up under readings marked with `>`, as in SKK dictionaries (`chou>` →
超, `>teki` → 的). Readings containing `>` are looked up without fuzzy search, and an ordinary conversion
without `>` never offers words that exist only under prefix or suffix readings.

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

- [Using Sekka](docs/usage.en.md) — converting, choosing candidates, symbols, word registration and everything else that works the same in every input method
- [Installation](docs/install.en.md) — Nix and NixOS, Cachix, Debian and Red Hat packages, releases without a package
- [Building](docs/build.en.md) — building from source and generating a dictionary
- [C ABI](docs/c-abi.en.md) — the functions input methods call
- [Upgrading to 0.5.0](docs/upgrade.en.md) — updating from 0.4.0 or earlier
- [Changes](CHANGELOG.md) — the changes of each version (in Japanese)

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

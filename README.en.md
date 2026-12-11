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
| `2023nen` | digit-leading -> `#`-substituted lookup | 二千二十三年 |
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

## C ABI

Input methods call the library through its C ABI. `cargo cinstall` installs the header
`include/sekka/sekka.h` and the pkg-config package `sekka` (`sekka.pc`), so
`pkg-config --cflags --libs sekka` wires it into a build. Function names start with `sekka_`;
an input context is created with `sekka_context_new` and freed with `sekka_context_free`. The
caller frees the string of every function returning `char *` with `sekka_free_string`. No
function crashes on a NULL pointer or a panic; each returns the failure value given below. The
shape (name, arguments, return value) and meaning of an existing function never change; new
decisions and features are only added as new functions.

This section mainly covers the functions added for the trigger key decision, the key settings, the candidate pages and the preedit state. The full contract of every function
is in the doc comments of `src/capi.rs`. Modifier values are Shift `0x1`, Ctrl `0x4`, Alt `0x8`
and Super `0x40`.

### Key decisions

- `int sekka_context_set_trigger_keys(SekkaContextFfi *ctx, const uint32_t *keys, uintptr_t count);`
  — sets the conversion trigger keys of `sekka_context_handle_key`. `keys[2*i]` is a keysym and
  `keys[2*i+1]` its modifiers; `count` is the number of pairs (0 to 16; 0 leaves no trigger
  key). Keys are compared after the same normalization as fcitx-utils' `Key::normalize()`
  (Ctrl+j and Ctrl+J are the same key). A new context has Ctrl+j alone. Whether an unmodified
  Space is one of the keys becomes SandS's `space_is_trigger`. Returns 1 when applied; 0 for a
  NULL `ctx`, a NULL `keys` with `count` above 0, a `count` above 16, or on panic, and the
  previous keys then stay.
- `int sekka_context_handle_key(SekkaContextFfi *ctx, uint32_t keysym, uint32_t modifiers, int is_release);`
  — the key entry point that also decides the conversion trigger in libsekka. A lone modifier
  key is not consumed and changes nothing. A release goes to the release path of
  `sekka_context_process_key_event`; with SandS on, an unmodified Space press goes to
  `sekka_context_process_key_event`; a trigger key goes to `sekka_context_trigger`; anything
  else goes to `sekka_context_process_key_event`. The committed text is taken with
  `sekka_context_poll_output` and the forward request with `sekka_context_take_forward_key`.
  Returns 1 when the key was consumed and 0 when it was not (0 also for NULL or on panic).
- `int sekka_context_query_key(const SekkaContextFfi *ctx, uint32_t keysym, uint32_t modifiers, int is_release);`
  — tells what `sekka_context_handle_key` would do with the key in the same state, without
  changing anything (not the context, the output, the forward request, the guide, or any
  dictionary's learning; meant for TSF's `OnTestKeyDown`). Returns `SEKKA_KEY_PASS` (0, not
  consumed), `SEKKA_KEY_EAT` (1, consumed and not forwarded) or `SEKKA_KEY_COMMIT_AND_FORWARD`
  (2, commit first, then let the application have the key). `SEKKA_KEY_PASS` for NULL or on
  panic.
- `int sekka_keysym_from_windows_key(uint32_t vk, uint32_t scan_code, int extended, uint32_t ch, uint32_t ch_plain, uint32_t modifiers, uint32_t *out_keysym, uint32_t *out_modifiers);`
  — a pure function (it calls no OS API) that reads a Windows key event as the keysym and
  modifiers of `sekka_context_handle_key` and `sekka_context_query_key`. `ch` is the character
  `ToUnicodeEx` gives with the modifiers as they are, `ch_plain` the one with Ctrl and Alt
  released (0 when none). Returns 1 after writing both outputs; 0 for a key with no keysym, a
  NULL output or on panic, and nothing is written then.
- `int sekka_key_from_string(const char *text, uint32_t *out_keysym, uint32_t *out_modifiers);`
  — reads a key string written the way fcitx5 writes it (`Control+j`, `semicolon`,
  `Shift+space`) as a keysym and modifiers. The modifiers `Control`, `Alt`, `Shift` and `Super`,
  joined with `+`, come before one key name. A key name is a case-sensitive xkb name (`a`, `J`,
  `semicolon`, `space`, `Return`, `BackSpace`, `F1`, `Prior`, ...), one printable character
  (`;` is the same as `semicolon`) or the `U3042` form; every keysym
  `sekka_keysym_from_windows_key` can return can be read. The result is as written, not
  normalized (`Control+J` is (`J`, Ctrl); as a trigger key it is the same as `Control+j`).
  Returns 1 after writing both outputs; the empty string is "no key" and writes (0, 0). 0 for a
  string that cannot be read (`return`, `control+j`, `Ctrl+j`, `Control+`, an unknown name),
  NULL, text that is not UTF-8 or on panic, and nothing is written then.

### Key settings

- `int sekka_context_set_sands(SekkaContextFfi *ctx, int enabled);` — sets SandS alone to
  `enabled != 0`. The sticky shift key, the hint key and whether an unmodified Space is a
  trigger key (`space_is_trigger`) do not change, so the order of the calls does not matter. A
  held Space and a pending sticky key are dropped. A new context starts with SandS off. Returns
  1 when applied; 0 for NULL or on panic.
- `int sekka_context_set_sticky_key(SekkaContextFfi *ctx, uint32_t keysym, uint32_t modifiers);`
  — sets the sticky shift key from a (keysym, modifiers) pair. A non-zero `modifiers` is not
  accepted: sticky shift is disabled and 0 is returned. A `keysym` of 0 disables it and returns
  1. Otherwise the keysym is accepted as the `sticky_keysym` of `sekka_context_set_key_options`
  is: 1 when accepted, and 0 with sticky shift disabled when not. SandS and `space_is_trigger`
  do not change; a held Space and a pending sticky key are dropped. When the hint key is the
  same key, sticky shift keeps it. 0 for NULL or on panic.
- `int sekka_context_set_hint_key_with_modifiers(SekkaContextFfi *ctx, uint32_t keysym, uint32_t modifiers);`
  — sets the hint key from a (keysym, modifiers) pair. With `modifiers` 0 it is the same as
  `sekka_context_set_hint_key(ctx, keysym)`, return value included. A non-zero `modifiers` is
  not accepted: hints are turned off and 0 is returned. 0 for NULL or on panic.
- `int sekka_context_set_release_forward_as_text(SekkaContextFfi *ctx, int enabled);`
  — for a frontend that cannot send a key to the application after the fact (TSF): sets to
  `enabled != 0` whether, when the handling of a key release asks for a forward (today only a
  SandS Space pressed and released alone), the key's character (`" "` for Space) is added to the
  end of the committed output (`sekka_context_poll_output`) instead of the forward. Then
  `sekka_context_take_forward_key` returns 0, and the consumed return value does not change. A
  forward asked for by a key press (Tab, Enter, an unused key after a sticky shift key, ...) does
  not change. `sekka_context_query_key` answers with the same setting (when on, a SandS Space
  tap's release is `SEKKA_KEY_EAT`). A held Space, a pending sticky key and the preedit do not
  change. A new context starts with it off, and fcitx5-sekka does not call it. Returns 1 when
  applied; 0 for NULL or on panic.

### Candidate pages and labels

The candidate window is open when n > 0, where n is `sekka_context_get_candidate_count`, k the
number of selection keys (`sekka_context_set_selection_keys`; 7 with the default `asdfjkl`) and
i `sekka_context_get_candidate_index`. Like the other candidate functions, these follow the
innermost step while registering a word.

- `int sekka_context_get_page_start(SekkaContextFfi *ctx);` — the index of the first candidate
  on the page of the selected candidate: `(i / k) * k` when i ≥ 0, 0 when nothing is selected.
  -1 when the window is closed, for NULL or on panic.
- `int sekka_context_get_page_candidate_count(SekkaContextFfi *ctx);` — the number of
  candidates on the page, `min(k, n - start)` (start is the first index of the page). 0 when
  the window is closed, for NULL or on panic.
- `int sekka_context_get_page_count(SekkaContextFfi *ctx);` — the number of pages, `ceil(n / k)`
  (`(n + k - 1) / k`). 0 when the window is closed, for NULL or on panic.
- `int sekka_context_get_current_page(SekkaContextFfi *ctx);` — the page being shown, counted
  from 0: `start / k`. -1 when the window is closed, for NULL or on panic.
- `char *sekka_context_get_page_label(SekkaContextFfi *ctx, int position);` — the label of
  `position` on the page: the selection key at `position` followed by `". "`, so with the
  default keys position 0 is `"a. "` and 6 is `"l. "`. Returned only for
  `0 <= position <` the number of candidates on the page; NULL for any other position, when the
  window is closed, for NULL or on panic. Free it with `sekka_free_string`.
- `int sekka_context_next_page(SekkaContextFfi *ctx);` — the next page, from the UI (a page
  button or the wheel). When `start + k < n`, selects candidate `start + k` the same way as
  `sekka_context_select_candidate` and returns 1.
- `int sekka_context_prev_page(SekkaContextFfi *ctx);` — the previous page. When `start > 0`,
  selects candidate `start - k` and returns 1.
- `int sekka_context_select_page(SekkaContextFfi *ctx, int page);` — the page `page`, counted
  from 0. When `0 <= page * k < n`, selects candidate `page * k` and returns 1.

The three page-moving functions commit nothing. When the page cannot move (past the last page,
before the first page, a page out of range), when the window is closed, for NULL or on panic,
they change nothing and return 0.

### Preedit state

- `int sekka_context_get_preedit_state(SekkaContextFfi *ctx);` — the state of the preedit, for
  a frontend that styles the preedit by its state (like the display attributes of TSF).
  - `SEKKA_PREEDIT_EMPTY` (0): `sekka_context_get_preedit` is empty.
  - `SEKKA_PREEDIT_INPUT` (1): being typed (romaji, including a hint such as `Kandou;ai`
    before it is converted).
  - `SEKKA_PREEDIT_CONVERTED` (2): the first candidate is staged in the preedit (after Ctrl-J,
    and after Esc or Ctrl-G back out of reselection), or reselecting (the candidate window is
    open).

  While registering a word, the preedit is the word being assembled and the state follows the
  innermost step (2 while that step stages a candidate or reselects, otherwise 1 for a
  non-empty word and 0 for an empty one). `SEKKA_PREEDIT_EMPTY` for NULL or on panic.

## Installation

Prebuilt binaries are provided for Linux on x86_64 only, through Nix (the flake) or as .deb and
.rpm packages on GitHub Releases. To use Sekka with fcitx5, install the addon,
[fcitx5-sekka](https://github.com/YuSabo90002/fcitx5-sekka), which brings libsekka with it (see
the installation section of the fcitx5-sekka README). This section covers libsekka on its own.

### Nix and NixOS

`packages.x86_64-linux.default` of the flake in this repository provides libsekka
(`lib/libsekka.so.0.14`, `lib/pkgconfig/sekka.pc`, `include/sekka/sekka.h` and
`bin/sekka-dict-tool`). There are no outputs for systems other than x86_64-linux.

```sh
nix profile install github:YuSabo90002/libsekka
```

On newer Nix, `nix profile add` can be used instead of `nix profile install`. To only build it
without installing (the result appears in `./result`):

```sh
nix build github:YuSabo90002/libsekka
```

To use it with fcitx5 on NixOS, put the package of the fcitx5-sekka flake in
`i18n.inputMethod.fcitx5.addons` (see the fcitx5-sekka README for an example).

### The Cachix binary cache

The CI of the public repositories pushes the build results of `master` and of `v*` tags to the
public Cachix cache `sekka` (<https://sekka.cachix.org>). With the cache, the Rust build does
not have to run locally. With the Cachix CLI, run the following (it adds the URL and the public
key of the cache to your Nix configuration):

```sh
cachix use sekka
```

On NixOS, write it in the configuration instead. Copy the public key exactly as shown on the
<https://sekka.cachix.org> page.

```nix
nix.settings.substituters = [ "https://sekka.cachix.org" ];
nix.settings.trusted-public-keys = [ "<the public key shown on https://sekka.cachix.org>" ];
```

- Using the cache means installing build results signed with that public key as they are,
  without building them again locally. Add it only if you trust that key.
- Adding yourself to Nix's `trusted-users` or enabling `accept-flake-config` is not
  recommended. Adding a user to `trusted-users` effectively gives that user root, and
  `accept-flake-config` accepts flakes changing your Nix configuration without asking. This
  flake has no `nixConfig`, so neither is needed.
- The cache only works when the package is built with the nixpkgs pinned by this flake's
  `flake.lock`. If you replace libsekka's nixpkgs with your own, for example with
  `inputs.libsekka.inputs.nixpkgs.follows`, the result differs from the CI build, the cache is
  not used, and the Rust build runs locally.

### Debian and Red Hat families (GitHub Releases)

When a `v*` tag is pushed to a public repository, its CI creates the GitHub Release of that
version and attaches the packages. Packages are provided only for the following releases
([Releases](https://github.com/YuSabo90002/libsekka/releases)).

| Distribution | Package |
|---|---|
| Ubuntu 26.04 LTS | `libsekka_<version>-1.ubuntu26.04_amd64.deb` |
| Fedora 44 | `libsekka-<version>-1.fc44.x86_64.rpm` |
| Fedora 45 | `libsekka-<version>-1.fc45.x86_64.rpm` |

Each Release also has `SHA256SUMS`, the SHA256 of every attached package in the `sha256sum`
format. The packages are not signed and are not served from a package repository, so check
them before installing, in the directory you downloaded them to:

```sh
sha256sum -c --ignore-missing SHA256SUMS
```

Then install the package (on Fedora 45, read `fc44` as `fc45`):

```sh
sudo apt install ./libsekka_<version>-1.ubuntu26.04_amd64.deb
```

```sh
sudo dnf install ./libsekka-<version>-1.fc44.x86_64.rpm
```

The package installs the shared library, `sekka.pc`, the C header and `sekka-dict-tool`. It
does not include the master dictionary (the dictionary is in the fcitx5-sekka package). To use
it with fcitx5, also install an fcitx5-sekka package that requires this version of libsekka. An
fcitx5-sekka package depends on the version of libsekka it requires, or a later version within
the same minor version (for example, install libsekka `0.13.x` for an fcitx5-sekka that requires
libsekka `0.13.0` or later and earlier than `0.14`). The version numbers of libsekka and
fcitx5-sekka are separate and do not always match. apt and dnf refuse a combination outside the
required range. The packages are not served from a repository, so new versions are not
delivered automatically. To update, download the package from the new Release and install it
the same way. When the new version is within the same minor version (a patch version), you may
replace libsekka alone.

### Releases without a package

No package is provided for these releases. fcitx5-sekka needs fcitx5 5.1.13 or later, and the
library is packaged only where the addon can be packaged:

- Debian 13 (trixie) and Debian 12 (bookworm): their fcitx5 is older than 5.1.13.
- Ubuntu 24.04 LTS and Ubuntu 22.04 LTS: their fcitx5 is older than 5.1.13.
- RHEL 8, 9 and 10 (including EPEL): no fcitx5 packages are available.
- Any architecture other than x86_64.

On other distributions, build from source as described in "Building" below.

## Building

Run these from the root of the libsekka repository (checkout):

```sh
cargo build --release
cargo test
```

Use [cargo-c](https://github.com/lu-zero/cargo-c) to produce the C ABI shared library and
`sekka.pc`:

```sh
cargo cinstall --release --prefix=/usr --libdir=lib
```

## Generating a dictionary

`sekka-dict-tool` converts the SKK dictionary format into the immutable master dictionary
format. The input encoding is auto-detected (UTF-8, then EUC-JP). Run these from the root of
the libsekka repository (checkout):

```sh
cargo build --release --bin sekka-dict-tool
./target/release/sekka-dict-tool convert SKK-JISYO.L --output master-dict.db
```

The output is mode 0444 (read-only). Rewriting the master dictionary while it is mmapped
takes the whole process down with SIGBUS, so it must never be placed at a writable path.

Use `dump` to inspect the contents of a user dictionary (it cannot run while fcitx5 has the
same dictionary open, because of sled's exclusive lock):

```sh
./target/release/sekka-dict-tool dump ~/.local/share/fcitx5/sekka/user-dict.db
```

The output is three tab-separated columns: reading, word, and the sequence number of the
last selection. `dump` neither migrates nor rewrites the dictionary, so dumping a 0.4.0 (or
earlier) dictionary as it is shows 0 in every third column. The output contains your input
history (readings and words) in plain text, so do not paste it into a shared place.

## Upgrading to 0.5.0

In 0.5.0 learning changed from a selection count (up to 0.4.0) to most-recently-selected
order. The user dictionary format changed with it, so read this before you update.

- **The migration happens once, automatically.** A 0.4.0 (or earlier) user dictionary is
  migrated to the new format on the first start of 0.5.0, and the order of the candidates for
  each reading is preserved. The migration prints nothing.
- **Downgrading is not supported.** A user dictionary in the new format cannot be read by a
  0.4.0 (or earlier) binary. If you go back to 0.4.0 or earlier, for example by rolling back a
  NixOS generation, the user dictionary lives outside the Nix store and stays in the new
  format, so learning and the words you registered stop working.
- **No backup copy is made automatically.** Nothing is saved before the migration, so before
  updating to 0.5.0, quit fcitx5 and copy `user-dict.db` by hand:

  ```sh
  cp -a ~/.local/share/fcitx5/sekka/user-dict.db ~/.local/share/fcitx5/sekka/user-dict.db.0.4.0-backup
  ```

  If you set `XDG_DATA_HOME`, use `$XDG_DATA_HOME/fcitx5/sekka/`; if you changed the user
  dictionary path in the settings, use `user-dict.db` at that path. To go back to 0.4.0 or
  earlier, quit fcitx5, move the new-format `user-dict.db` aside, and restore the copy under
  the original name. Without the copy, learning and registered words are not available. The
  copy also holds your input history in plain text, so do not leave it in a shared place.
- **The master dictionary is incompatible in one direction too.** A `master-dict.db` built
  with the 0.4.0 `sekka-dict-tool` is read by 0.5.0 as it is, so you do not need to rebuild
  it. A `master-dict.db` rebuilt with the 0.5.0 `sekka-dict-tool convert` cannot be read by a
  0.4.0 (or earlier) binary (a lookup returns only the generated candidates such as hiragana
  and katakana). When you go back to 0.4.0 or earlier, use a `master-dict.db` built with the
  0.4.0 tool.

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

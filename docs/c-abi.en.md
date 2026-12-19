# libsekka — C ABI

[日本語版 / Japanese version](c-abi.md)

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
- `int sekka_keysym_from_ibus_key(uint32_t keyval, uint32_t keycode, uint32_t state, uint32_t *out_keysym, uint32_t *out_modifiers, int *out_is_release);`
  — a pure function that reads an IBus key event (keyval, keycode, state) as the keysym,
  modifiers and release flag of `sekka_context_handle_key` and `sekka_context_query_key`. The
  result is the key fcitx5-sekka passes to libsekka for the same event. Only Shift `0x1`, Ctrl
  `0x4`, Alt `0x8` and Super `0x40` (MOD4 `1 << 6` or SUPER `1 << 26`) are kept; Caps Lock, Num
  Lock and the other bits are dropped. With Ctrl or Super a lowercase letter becomes uppercase,
  ISO_Left_Tab becomes Tab, and any other keyval is as it is. `out_is_release` is 1 when `state`
  has `1 << 30` (release), otherwise 0. `keycode` does not affect the result for now. Returns 1
  after writing the three outputs; 0 for a NULL output, keyval 0 or on panic, and nothing is
  written then.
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
- `int sekka_context_set_selection_keys_v2(SekkaContextFfi *ctx, const char *keys);`
  — sets the candidate selection keys like `sekka_context_set_selection_keys`, but also accepts
  symbols. `keys` is 1 to 10 characters, each a lowercase letter (`a`-`z`), a digit (`0`-`9`) or
  a printable ASCII symbol (0x21 to 0x7E other than a letter or a digit), with no repeats
  (`asdfjkl;`, `aoeuhtns`); the order is the label order and the length the page size.
  Uppercase letters, Space and non-ASCII bytes are rejected. A symbol selection key picks a
  candidate only while the candidate window is open; outside it the key keeps its usual meaning.
  While the window is open a selection key comes before the hint key, and a selection key that
  is not a letter also comes before sticky shift and SandS (a pending sticky key is dropped, a
  held Space counts as used). Returns 1 when applied; 0 for NULL, a rejected value or on panic,
  and the previous keys then stay. `sekka_context_set_selection_keys` is unchanged.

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

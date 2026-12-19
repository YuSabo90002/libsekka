# libsekka — C ABI

[English version](c-abi.en.md)

## C ABI

入力メソッドからは C ABI で呼ぶ。`cargo cinstall` がヘッダ `include/sekka/sekka.h` と
pkg-config の `sekka`（`sekka.pc`）を置くので、`pkg-config --cflags --libs sekka` でビルドに
つなぐ。関数名は `sekka_` で始まり、入力のコンテキストは `sekka_context_new` で作って
`sekka_context_free` で解く。`char *` を返す関数の文字列は呼び出し側が `sekka_free_string` で
解く。どの関数も NULL のポインタとパニックで落ちず、下に書いた失敗の値を返す。既存の関数の形
（名前・引数・戻り値）と意味は変えず、新しい判断や機能は新しい関数として足すだけにしている。

ここでは主に、変換キーの判定・キーの設定・候補のページ・プリエディットの状態のために足した関数を書く。どの関数の詳しい約束も `src/capi.rs` の doc
コメントにある。修飾の値は Shift `0x1`・Ctrl `0x4`・Alt `0x8`・Super `0x40`。

### キーの判定

- `int sekka_context_set_trigger_keys(SekkaContextFfi *ctx, const uint32_t *keys, uintptr_t count);`
  — `sekka_context_handle_key` の変換キーを決める。`keys[2*i]` が keysym、`keys[2*i+1]` が
  修飾で、`count` は組の数（0〜16、0 なら変換キー無し）。キーは fcitx-utils の
  `Key::normalize()` と同じ正規化をしてから比べる（Ctrl+j と Ctrl+J は同じ）。新しい
  コンテキストは Ctrl+j だけ。修飾無しの Space を含むかが SandS の `space_is_trigger` になる。
  適用したら 1。NULL の `ctx`、`count` が 1 以上で `keys` が NULL、`count` が 16 を超える、
  パニックのときは 0 で、前のキーが残る。
- `int sekka_context_handle_key(SekkaContextFfi *ctx, uint32_t keysym, uint32_t modifiers, int is_release);`
  — 変換キーの判定も libsekka で行うキーの入口。修飾キーだけの打鍵は食べずに何も変えない。
  離した打鍵は `sekka_context_process_key_event` の離す側に、SandS が有効なときの修飾無しの
  Space の押下は `sekka_context_process_key_event` に、変換キーは `sekka_context_trigger` に、
  それ以外は `sekka_context_process_key_event` に渡す。確定した文字列は
  `sekka_context_poll_output`、キーの素通しの求めは `sekka_context_take_forward_key` で受け取る。
  食べたら 1、食べなければ 0（NULL・パニックも 0）。
- `int sekka_context_query_key(const SekkaContextFfi *ctx, uint32_t keysym, uint32_t modifiers, int is_release);`
  — 同じ状態・同じキーで `sekka_context_handle_key` がどうするかを、何も変えずに答える
  （コンテキスト・出力・素通しの求め・ガイド・辞書の学習のどれも変わらない。TSF の
  `OnTestKeyDown` 向け）。`SEKKA_KEY_PASS`（0、食べない）・`SEKKA_KEY_EAT`（1、食べて素通し
  しない）・`SEKKA_KEY_COMMIT_AND_FORWARD`（2、確定してからキーをアプリに渡す）のどれかを返す。
  NULL・パニックは `SEKKA_KEY_PASS`。
- `int sekka_keysym_from_windows_key(uint32_t vk, uint32_t scan_code, int extended, uint32_t ch, uint32_t ch_plain, uint32_t modifiers, uint32_t *out_keysym, uint32_t *out_modifiers);`
  — Windows のキーの打鍵を `sekka_context_handle_key` と `sekka_context_query_key` の keysym と
  修飾に写す純粋な関数（OS の API は呼ばない）。`ch` は修飾そのままの `ToUnicodeEx` の文字、
  `ch_plain` は Ctrl と Alt を離した文字（無ければ 0）。写せたら2つの出力に書いて 1。写せない
  キー・出力が NULL・パニックは 0 で、何も書かない。
- `int sekka_keysym_from_ibus_key(uint32_t keyval, uint32_t keycode, uint32_t state, uint32_t *out_keysym, uint32_t *out_modifiers, int *out_is_release);`
  — IBus のキーの打鍵（keyval・keycode・state）を `sekka_context_handle_key` と
  `sekka_context_query_key` の keysym・修飾・離しに写す純粋な関数。fcitx5-sekka が同じ打鍵で
  libsekka に渡すキーと同じになる。修飾は Shift `0x1`・Ctrl `0x4`・Alt `0x8`・Super `0x40`
  （MOD4 `1 << 6` か SUPER `1 << 26`）の4つだけを残し、CapsLock・NumLock などほかのビットは落とす。
  Ctrl か Super があれば英小文字は大文字に、ISO_Left_Tab は Tab に、それ以外の keyval はそのまま。
  `state` に `1 << 30`（離し）があれば `out_is_release` は 1、無ければ 0。`keycode` は今は結果に
  効かない。3つの出力に書いたら 1。出力が NULL・`keyval` が 0・パニックは 0 で、何も書かない。
- `int sekka_key_from_string(const char *text, uint32_t *out_keysym, uint32_t *out_modifiers);`
  — fcitx5 の書き方のキーの文字列（`Control+j`・`semicolon`・`Shift+space`）を keysym と修飾に
  読む。修飾 `Control`・`Alt`・`Shift`・`Super` を `+` でつないだ後にキー名を1つ書く。キー名は
  大小を区別する xkb の名前（`a`・`J`・`semicolon`・`space`・`Return`・`BackSpace`・`F1`・
  `Prior` など）、印字できる1文字（`;` は `semicolon` と同じ）、または `U3042` の形で、
  `sekka_keysym_from_windows_key` が返しうる keysym はすべて読める。書かれたとおりに返し、
  正規化はしない（`Control+J` は (`J`, Ctrl)。変換キーとしては `Control+j` と同じ）。読めたら
  2つの出力に書いて 1、空文字列は「キー無し」で (0, 0) を書いて 1。読めない文字列（`return`・
  `control+j`・`Ctrl+j`・`Control+`・知らない名前）・NULL・UTF-8 でない・パニックは 0 で、
  何も書かない。

### キーの設定

- `int sekka_context_set_sands(SekkaContextFfi *ctx, int enabled);` — SandS だけを
  `enabled != 0` にする。sticky のキー・ヒントのキー・修飾無しの Space が変換キーか
  （`space_is_trigger`）は変えないので、呼ぶ順に左右されない。押されたままの Space と保留の
  sticky のキーは捨てる。新しいコンテキストは SandS 無効。適用したら 1、NULL・パニックは 0。
- `int sekka_context_set_sticky_key(SekkaContextFfi *ctx, uint32_t keysym, uint32_t modifiers);`
  — sticky shift のキーを (keysym, 修飾) で決める。`modifiers` が 0 でなければ受け付けず、
  sticky を無効にして 0。`keysym` が 0 なら無効にして 1。それ以外は
  `sekka_context_set_key_options` の `sticky_keysym` と同じ受け付け方で、受け付けたら 1、
  受け付けなければ無効にして 0。SandS と `space_is_trigger` は変えず、押されたままの Space と
  保留の sticky のキーは捨てる。ヒントのキーと同じキーなら sticky が勝つ。NULL・パニックは 0。
- `int sekka_context_set_hint_key_with_modifiers(SekkaContextFfi *ctx, uint32_t keysym, uint32_t modifiers);`
  — ヒントのキーを (keysym, 修飾) で決める。`modifiers` が 0 なら
  `sekka_context_set_hint_key(ctx, keysym)` と同じ（戻り値も）。0 でなければ受け付けず、
  ヒントを無効にして 0。NULL・パニックは 0。
- `int sekka_context_set_release_forward_as_text(SekkaContextFfi *ctx, int enabled);`
  — キーを後からアプリに送れないフロントエンド（TSF）向けに、キーの離しの処理が素通しを
  求めるとき（今は SandS の Space の単独タップだけ）、素通しの代わりにそのキーの文字（Space なら
  `" "`）を確定の出力（`sekka_context_poll_output`）の末尾に足す設定を `enabled != 0` にする。
  そのとき `sekka_context_take_forward_key` は 0 を返し、食べたかの戻り値は変わらない。押しの
  時点の素通し（Tab・Enter・sticky の後の未消費のキーなど）は変わらない。
  `sekka_context_query_key` も同じ設定で答える（on の SandS のタップの離しは `SEKKA_KEY_EAT`）。
  押されたままの Space・保留の sticky のキー・プリエディットは変えない。新しいコンテキストは
  off で、fcitx5-sekka は呼ばない。適用したら 1、NULL・パニックは 0。
- `int sekka_context_set_selection_keys_v2(SekkaContextFfi *ctx, const char *keys);`
  — `sekka_context_set_selection_keys` と同じく候補の選択キーを決めるが、記号も受け付ける。
  `keys` は 1〜10 文字で、各文字は英小文字（`a`〜`z`）・数字（`0`〜`9`）・記号（0x21〜0x7E の
  うち英字・数字以外の印字できる ASCII）のどれかで、重ねない（`asdfjkl;`・`aoeuhtns`）。並びが
  ラベルの順、文字数が1ページの件数。大文字・スペース・ASCII でないバイトは受け付けない。記号の
  選択キーが候補を選ぶのは候補ウィンドウが開いている間だけで、外ではそのキーの今の働きのまま。
  ウィンドウが開いている間は選択キーがヒントのキーより先で、英字でない選択キーは sticky shift と
  SandS よりも先（保留の sticky のキーは捨て、押されたままの Space は使われたものとする）。
  適用したら 1。NULL・受け付けない値・パニックは 0 で、前のキーが残る。
  `sekka_context_set_selection_keys` は変わらない。

### 候補のページとラベル

候補ウィンドウが開いているのは n > 0 のとき。n は `sekka_context_get_candidate_count`、k は
選択キーの文字数（`sekka_context_set_selection_keys`、既定の `asdfjkl` で 7）、i は
`sekka_context_get_candidate_index`。ほかの候補の関数と同じく、単語登録の中では一番内側の段に
従う。

- `int sekka_context_get_page_start(SekkaContextFfi *ctx);` — 選んでいる候補のページの先頭の
  番号。i ≥ 0 なら `(i / k) * k`、何も選んでいなければ 0。閉じている・NULL・パニックは -1。
- `int sekka_context_get_page_candidate_count(SekkaContextFfi *ctx);` — ページの候補の数
  `min(k, n - start)`（start はページの先頭）。閉じている・NULL・パニックは 0。
- `int sekka_context_get_page_count(SekkaContextFfi *ctx);` — ページの数 `ceil(n / k)`
  （`(n + k - 1) / k`）。閉じている・NULL・パニックは 0。
- `int sekka_context_get_current_page(SekkaContextFfi *ctx);` — 表示中のページ（0 始まり）
  `start / k`。閉じている・NULL・パニックは -1。
- `char *sekka_context_get_page_label(SekkaContextFfi *ctx, int position);` — ページの
  `position` 番目のラベル。選択キーの `position` 番目の1文字の後に `". "` を付けた文字列で、
  既定では position 0 が `"a. "`、6 が `"l. "`。`0 <= position <` ページの候補の数 のときだけ
  返し、範囲外・閉じている・NULL・パニックは NULL。`sekka_free_string` で解く。
- `int sekka_context_next_page(SekkaContextFfi *ctx);` — UI（ページのボタンやホイール）からの
  次ページ。`start + k < n` なら候補 `start + k` を `sekka_context_select_candidate` と同じ道で
  選んで 1。
- `int sekka_context_prev_page(SekkaContextFfi *ctx);` — 前ページ。`start > 0` なら候補
  `start - k` を選んで 1。
- `int sekka_context_select_page(SekkaContextFfi *ctx, int page);` — 0 始まりの `page` 番目の
  ページへ。`0 <= page * k < n` なら候補 `page * k` を選んで 1。

ページを動かす3つの関数は何も確定しない。動けないとき（最後のページの次・最初のページの前・
範囲外のページ）と、閉じている・NULL・パニックのときは何も変えずに 0。

### プリエディットの状態

- `int sekka_context_get_preedit_state(SekkaContextFfi *ctx);` — プリエディットの状態を返す
  （TSF の表示属性のように、状態で見た目を変えるフロントエンド向け）。
  - `SEKKA_PREEDIT_EMPTY`（0）: `sekka_context_get_preedit` が空。
  - `SEKKA_PREEDIT_INPUT`（1）: 打っている途中（ローマ字、変換前のヒント `Kandou;ai` を含む）。
  - `SEKKA_PREEDIT_CONVERTED`（2）: 第1候補をプリエディットに置いている（Ctrl-J の後、選び
    直しから Esc・Ctrl-G で戻った後）か、選び直し中（候補ウィンドウが開いている）。

  単語登録の中では、プリエディットは組み立て中の単語で、状態は一番内側の段に従う（その段が
  候補を置いているか選び直し中なら 2、そうでなければ単語が空でなければ 1、空なら 0）。
  NULL・パニックは `SEKKA_PREEDIT_EMPTY`。

# libsekka

日本語かな漢字変換ライブラリ（Rust）。[Sekka](https://github.com/kiyoka/sekka)（石火、
Kiyoka Nishiyama 作）の変換モデルを実装し、C ABI を通じて入力メソッドから利用できる。

fcitx5 用のアドオンは [fcitx5-sekka](https://github.com/YuSabo90002/fcitx5-sekka)。

[English version](README.en.md)

## Sekka の変換モデル

ローマ字入力の**大文字の位置**が変換の種類を決める（モード切替のキーを持たない）。

| 入力 | 変換 | 結果 |
|---|---|---|
| `kanji` | 全小文字 → ひらがなのまま | かんじ |
| `Kanji` | 先頭大文字 → 漢字変換 | 漢字 |
| `kanJi` | 途中大文字 → 送り仮名付き変換 | 感じ |
| `OkonaU` | 先頭＋末尾大文字 → 送り仮名マーカー | 行う |
| `2023` | 数字のみ → 4候補固定 | ２０２３ / 2023 / 二〇二三 / 二千二十三 |
| `2023nen` | 数字始まり → `#` 置換辞書引き | 二千二十三年 |
| `.` | 記号 → 辞書の記号候補 | ． / ・ / 。 / … |

候補の検索は4段構造で、本家に準拠する。

1. 完全一致
2. Jaro-Winkler 類似度 1.0（ローマ字同士）
3. SymSpell（かな同士の編集距離 ≤ 1）
4. Jaro-Winkler 類似度 0.94 以上

これにより `Nihogno`（タイプミス）や `Konnitiha`（訓令式）からも意図した語に到達する。

接頭辞・接尾辞は SKK 辞書と同じく `>` 付きの読みで引く。`>` はローマ字の一部としてためておき、
変換したときだけ読みの印として解釈する。`chou>` を変換すると読み「ちょう>」（超）を、変換した語の
直後に打った `>teki` を変換すると読み「>てき」（的）を引く（`Nihon` → 日本、続けて `>teki` →
日本的。接頭辞・接尾辞と前後の語は別々の変換になる）。`>` を打った時点で、表示中の語は確定する。
変換しなければ、`>` を含む入力はそのままの文字で確定する（`a>b` → a>b）。`>` を含む読みは完全
一致と生成候補（ひらがな・カタカナ・ローマ字）だけで引き、あいまい検索はかけない。逆に、`>` を
含まない普通の変換には、接頭辞・接尾辞の読みにしか無い語は出ない。送り仮名付きの接尾辞には
対応していない。

単語登録の中では、登録する単語がカーソルを持つ。← と → で1文字ずつ、Home と End で先頭と末尾へ
動かし（テンキーの同じキーも含む）、入力や変換の結果はカーソルの位置に入る。BackSpace はカーソルの
前の1文字を、Delete はカーソルの後ろの1文字を消す。ローマ字の打ちかけや変換中にこれらのキーを
押すと、次の字を打ったときと同じもの（選び直しの間は選んでいる候補）をまずカーソルの位置に確定し、
それから動く（Delete はカーソルの後ろの1文字を消す）。

## 構成

- 不変マスター辞書フォーマット: 単一ファイル・読み取り専用 mmap・キー順ソート＋二分探索。
  ローマ字プレフィックス索引と SymSpell 削除バリアント索引を同梱する（`FORMAT_VERSION = 2`）。
  SKK-JISYO.L 全体で 175,789 キー / 約 36.6 MB。
- ユーザー辞書: sled バックエンド。確定した候補に「最後に選んだ」通し番号を記録し、次の変換で各段（完全一致／あいまい一致）の中で最後に選んだ語を先頭に並べる（MRU）。単語登録も同じ記録を使う。
- 変換処理中に外部サーバーへ通信しない（本家の sekka-server 相当の機能は持たない）。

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

## インストール

ビルド済みのものは Linux の x86_64 向けだけで、Nix（flake）か、GitHub Release の .deb・.rpm で
入れる。fcitx5 で Sekka を使うときは、アドオンの
[fcitx5-sekka](https://github.com/YuSabo90002/fcitx5-sekka) を入れれば libsekka も一緒に入る
（入れ方は fcitx5-sekka の README のインストールの節）。ここでは libsekka 単体の入れ方を書く。

### Nix・NixOS

このリポジトリの flake の `packages.x86_64-linux.default` が libsekka を出す
（`lib/libsekka.so.0.14`、`lib/pkgconfig/sekka.pc`、`include/sekka/sekka.h`、
`bin/sekka-dict-tool`）。x86_64-linux 以外のシステムには出力が無い。

```sh
nix profile install github:YuSabo90002/libsekka
```

新しい Nix では `nix profile install` の代わりに `nix profile add` でもよい。インストールせずに
ビルドだけするなら次を打つ（結果は `./result` に出る）。

```sh
nix build github:YuSabo90002/libsekka
```

NixOS の fcitx5 で使うときは、fcitx5-sekka の flake のパッケージを
`i18n.inputMethod.fcitx5.addons` に入れる（設定例は fcitx5-sekka の README）。

### Cachix のバイナリキャッシュ

公開リポジトリの CI は、`master` と `v*` のタグのビルド結果を Cachix の公開キャッシュ `sekka`
（<https://sekka.cachix.org>）に載せている。キャッシュを使うと、Rust のビルドを手元で
せずに済む。Cachix の CLI を使うなら次を打つ（キャッシュの URL と公開鍵が Nix の設定に
書き足される）。

```sh
cachix use sekka
```

NixOS では設定に書く。公開鍵の値は <https://sekka.cachix.org> のページに出ているものを
そのまま写す。

```nix
nix.settings.substituters = [ "https://sekka.cachix.org" ];
nix.settings.trusted-public-keys = [ "<https://sekka.cachix.org に出ている公開鍵>" ];
```

- キャッシュを使うことは、その公開鍵で署名されたビルド結果を、手元でビルドし直さずにそのまま
  入れることを意味する。この鍵を信頼できるときだけ足す。
- 自分を Nix の `trusted-users` に足すことや `accept-flake-config` を有効にすることは勧めない。
  `trusted-users` への追加は実質 root を渡すことになり、`accept-flake-config` は flake が Nix の
  設定を書き換えるのを確かめずに受け入れる。この flake は `nixConfig` を持たないので、どちらも
  要らない。
- キャッシュが効くのは、この flake の `flake.lock` が固定した nixpkgs でビルドするときだけ。
  `inputs.libsekka.inputs.nixpkgs.follows` などで libsekka の nixpkgs を自分のものに差し替えると、
  CI のビルド結果と別物になってキャッシュが効かず、手元で Rust のビルドが走る。

### Debian 系・Red Hat 系（GitHub Release）

公開リポジトリに `v*` のタグを付けると、CI がその版の GitHub Release を作り、パッケージを
添付する。パッケージがあるのは次の版だけ（[Releases](https://github.com/YuSabo90002/libsekka/releases)）。

| ディストリ | パッケージ |
|---|---|
| Ubuntu 26.04 LTS | `libsekka_<版>-1.ubuntu26.04_amd64.deb` |
| Fedora 44 | `libsekka-<版>-1.fc44.x86_64.rpm` |
| Fedora 45 | `libsekka-<版>-1.fc45.x86_64.rpm` |

各 Release には、添付したパッケージすべての SHA256 を `sha256sum` の形式で並べた `SHA256SUMS`
も付いている。パッケージは署名しておらず、パッケージのリポジトリからも配っていないので、
入れる前にパッケージを取ったディレクトリで確かめる。

```sh
sha256sum -c --ignore-missing SHA256SUMS
```

確かめたら入れる（Fedora 45 では `fc44` を `fc45` に読み替える）。

```sh
sudo apt install ./libsekka_<版>-1.ubuntu26.04_amd64.deb
```

```sh
sudo dnf install ./libsekka-<版>-1.fc44.x86_64.rpm
```

パッケージは共有ライブラリ・`sekka.pc`・C ヘッダ・`sekka-dict-tool` を入れる。マスター辞書は
含まない（辞書は fcitx5-sekka のパッケージに入っている）。fcitx5 で使うときは、この版の
libsekka を求める fcitx5-sekka のパッケージも一緒に入れる。fcitx5-sekka のパッケージは、それが
求める版の libsekka（同じマイナー版の中でそれ以上）に依存する（例: libsekka `0.13.0` 以上 `0.14`
未満を求める fcitx5-sekka には libsekka `0.13.x` を入れる）。libsekka と fcitx5-sekka の版の番号は
別々で、そろっているとは限らない。求める範囲の外の組み合わせは apt・dnf が入れない。
リポジトリから配っていないので、新しい版は自動では届かない。更新するときは新しい Release から
取り直して同じように入れる。同じマイナー版の中の新しい版（パッチ版）なら libsekka だけを
入れ替えてよい。

### パッケージの無い版

次の版にはパッケージを作らない。fcitx5-sekka が fcitx5 5.1.13 以降を要るので、アドオンの
パッケージを作れる版にだけ libsekka のパッケージも作る。

- Debian 13（trixie）・Debian 12（bookworm）: fcitx5 が 5.1.13 より古い。
- Ubuntu 24.04 LTS・Ubuntu 22.04 LTS: fcitx5 が 5.1.13 より古い。
- RHEL 8・9・10（EPEL を含む）: fcitx5 のパッケージが無い。
- x86_64 以外のアーキテクチャ。

ほかのディストリでは、下の「ビルド」の節のとおりソースからビルドする。

## ビルド

libsekka のリポジトリ（チェックアウト）の根で次を打つ。

```sh
cargo build --release
cargo test
```

C ABI 共有ライブラリと `sekka.pc` を出すには [cargo-c](https://github.com/lu-zero/cargo-c)
を使う。

```sh
cargo cinstall --release --prefix=/usr --libdir=lib
```

## 辞書の生成

`sekka-dict-tool` が SKK 辞書形式から不変マスター辞書フォーマットへ変換する。
入力のエンコーディングは自動判別（UTF-8 → EUC-JP）。
libsekka のリポジトリ（チェックアウト）の根で次を打つ。

```sh
cargo build --release --bin sekka-dict-tool
./target/release/sekka-dict-tool convert SKK-JISYO.L --output master-dict.db
```

生成物は 0444（読み取り専用）になる。マスター辞書は mmap 中に書き換えられると SIGBUS で
プロセスごと落ちるため、書き込み可能なパスに置いてはならない。

ユーザー辞書の中身を確認するには `dump` を使う（fcitx5 が同じ辞書を開いている間は
sled の排他ロックにより実行できない）。

```sh
./target/release/sekka-dict-tool dump ~/.local/share/fcitx5/sekka/user-dict.db
```

出力は「読み」「語」「最後に選んだ通し番号」のタブ区切り3列。`dump` は辞書を移行も
書き換えもしないので、0.4.0 以前の形式のまま `dump` すると3列目はすべて 0 になる。
出力には入力の履歴（読みと語）が平文で入るので、共有の場所には貼らないこと。

## 更新の注意（0.5.0）

0.5.0 で学習が「選んだ回数」（0.4.0 まで）から「最後に選んだ順」に変わった。ユーザー辞書の
形式も変わるので、更新の前に次を読んでおくこと。

- **移行は一度だけ、自動で行われる。** 0.4.0 以前のユーザー辞書は 0.5.0 の最初の起動で新形式へ
  移行され、各読みの候補の順位は保たれる。移行は何も表示しない。
- **ダウングレードはできない。** 新形式のユーザー辞書は 0.4.0 以前のバイナリでは読めない。
  NixOS の世代ロールバックなどで 0.4.0 以前に戻すと、ユーザー辞書は Nix store の外にあって
  新形式のまま残るので、学習と登録した語が使えなくなる。
- **退避のコピーは自動では作られない。** 移行の前にバックアップは取られないので、0.5.0 へ
  更新する前に、fcitx5 を終了してから `user-dict.db` を手でコピーしておく。

  ```sh
  cp -a ~/.local/share/fcitx5/sekka/user-dict.db ~/.local/share/fcitx5/sekka/user-dict.db.0.4.0-backup
  ```

  `XDG_DATA_HOME` を設定しているときは `$XDG_DATA_HOME/fcitx5/sekka/` の下、設定でユーザー辞書の
  パスを変えているときはそのパスの `user-dict.db` を対象にする。
  0.4.0 以前へ戻すときは、fcitx5 を終了してから新形式の `user-dict.db` を別名へ退け、コピーを
  元の名前に戻す。コピーが無いまま戻すと、学習と登録した語は使えない。コピーにも入力の履歴が
  平文で入るので、共有の場所には置かないこと。
- **マスター辞書にも向きのある非互換がある。** 0.4.0 の `sekka-dict-tool` で作った
  `master-dict.db` は 0.5.0 でそのまま読めるので、作り直さなくてよい。0.5.0 の
  `sekka-dict-tool convert` で作り直した `master-dict.db` は 0.4.0 以前のバイナリでは読めない
  （引いても候補が平仮名・片仮名などの生成候補だけになる）。0.4.0 以前へ戻すときは、0.4.0 の
  ツールで作った `master-dict.db` を使うこと。

## ライセンス

GPL-3.0-or-later。詳細は [LICENSE](LICENSE)。

本家 Sekka（<https://github.com/kiyoka/sekka>、master @ `0f73ee9`、2026-09-23 取得）から
移植した部分がある。該当ファイルには SPDX ヘッダで Kiyoka Nishiyama の著作権表示と
移植元を明記している。

- `src/kana_romaji.rs` — `emacs/sekka-jarowinkler.el`（かな→ヘボン式ローマ字表の全文転記）
- `src/fuzzy.rs` — `emacs/sekka-jarowinkler.el`、`emacs/sekka-tests.el`
- `src/roman_index.rs` — `emacs/sekka-jarowinkler.el`、`emacs/sekka-jisyo.el`
- `src/symspell.rs` — `emacs/sekka-symspell.el`
- `src/candidate.rs` — `emacs/sekka-sharp-number.el`、`emacs/sekka-tests.el`
- `src/conversion.rs` — `emacs/sekka-henkan.el`

上記以外のファイルはコードを移植していない。変換の挙動は本家を手本にしているが、意図して本家から変えた所がある（例: 0.11.0 からの、SymSpell の段の中の候補の並べ方）。

辞書データ（SKK-JISYO.L、<https://github.com/skk-dev/dict>）は GPL-2.0 以降であり、
本リポジトリには含まれない。`sekka-dict-tool` が生成する `master-dict.db` はその派生物で
あることに注意（配布する場合は SKK-JISYO.L のライセンスに従うこと）。

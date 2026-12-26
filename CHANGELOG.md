# libsekka の変更点

版ごとの変更点を新しい順に書きます。各版の節は、[リリースのページ](https://github.com/YuSabo90002/libsekka/releases)にもそのまま載ります。

## v0.21.1

**直したところ**

- 「熱する」「達する」「発する」のように、漢字の読みが「っ」で終わる語を `NesSuru` と打って変換できるようになりました。これまでは「ねsする」になっていました。2つ続く文字の2つ目を大文字にすると「っ」は漢字の読みに、1つ目を大文字にすると送り仮名に入ります（`KaTta` → 買った）。SKK と同じ決まりです。

## v0.21.0

- C ABI に `sekka_context_get_live_guide_text`・`sekka_context_get_settled_guide_text` を足しました。「いま Ctrl-J を押すと出る語」を、角括弧を付けずに返します。これまでの `sekka_context_get_live_guide`・`sekka_context_get_settled_guide` は、角括弧を付けたまま返します。

変換の動きは変わりません。

## v0.20.0

**打ち方が変わったところ**

- 中点（・）は `z/` ではなく `z,` で打ちます。`/` は、英字と日本語の区切りだけに使います。
- `z,` で出ていた ‥ は、`..` で打ちます。

**新しくできること**

- 記号をローマ字と続けて打てるようになりました。`desu.` Ctrl-J で「です。」、`KaKu.` Ctrl-J で「書く。」になります。`.` `,` `?` `!` `:` `;` `..` `...` も変換できます。一覧は[使い方の「記号」](https://github.com/YuSabo90002/libsekka/blob/master/docs/usage.md#記号)にあります。
- 半角の括弧を漢字の語の前に付けるときは、`(/Nihongo` のように `/` で区切ります。
- 大文字の入った語でも、数字を変換できるようになりました（`Dai3kai` → 第３回、`S50` → 昭和50年）。

**直したところ**

- 「昭和#0年」のような、数字の入る場所の印が残った語が候補に出ることがありました。出ないようにしました。

**文書**

- どの版の Sekka でも同じ操作を、[Sekka の使い方](https://github.com/YuSabo90002/libsekka/blob/master/docs/usage.md)にまとめました。

## v0.19.1

- IBus のキーを libsekka のキーに写す関数 `sekka_keysym_from_ibus_key` を C ABI に足しました。

変換の動きは変わりません。

## v0.19.0

- 要らない候補を、Ctrl-X で辞書から消せるようになりました。消す前に確認が出ます。消した語は、Ctrl-R で登録し直すとまた出ます。
- いま Ctrl-J を押すと出る語が、ローマ字を打っている間いつも出るようになりました。これまでは、Ctrl-J を押してから30秒の間だけでした。
- C ABI に `sekka_context_get_purge_prompt`・`sekka_context_get_live_guide`・`sekka_context_get_settled_guide`・`sekka_context_live_guide_change_ms` を足しました。

## v0.18.0

- 送り仮名のある語も、Ctrl-R で登録できるようになりました（`ShiraBeru` で「調べる」など）。
- 単語登録の間、打っている途中と変換中の部分に下線が付くようになりました。
- C ABI に `sekka_context_get_registration_segment_start` を足しました。

## v0.17.0

- ローマ字を打っている途中から、Ctrl-U（ひらがな）・Ctrl-I と Ctrl-K（カタカナ）・Ctrl-L（半角の英字）・Ctrl-E（全角の英字）で直接その文字にできるようになりました。このため、ローマ字を打っている途中のこれらのキーは、アプリに届かなくなりました。
- 変換した直後にも、Ctrl-L と Ctrl-E が使えるようになりました。
- `[` と `]` だけを打って Ctrl-J を押すと、「 と 」になります。

## v0.16.0

- 候補を選ぶキーを、文字列で自由に決められるようになりました。英小文字・数字・記号を1〜10文字並べます（例 `asdfjkl;`）。
- C ABI に `sekka_context_set_selection_keys_v2` を足しました。

## v0.15.0

- 記号を打てるようになりました。`z.` Ctrl-J で「…」、`zk` Ctrl-J で「↑」などです。
- 丸数字を打てるようになりました（`c1` Ctrl-J で ①、`c0` Ctrl-J で ⑩）。

## v0.14.0

- Windows でビルドできるようになりました。
- C ABI に、キーの処理の入口・変換キーの判定・候補のページとラベル・SandS などの関数を足しました。一覧は[C ABI の文書](https://github.com/YuSabo90002/libsekka/blob/master/docs/c-abi.md)にあります。
- インストールされるヘッダーの型の名前が `SekkaSekkaContextFfi` のように重なっていたのを、`SekkaContextFfi` などに直しました。

## v0.13.0

- 変換した後からでも、ヒントで候補を絞れるようになりました（`Kandou` Ctrl-J で「感動」が出てから、`;aida` Ctrl-J で「間道」）。

## v0.12.1

- ユーザー辞書を閉じた直後に開き直すと、失敗することがありました。少し待って開き直すようにしました。
- .deb のファイル名から `~` を無くしました。

## v0.12.0

- Nix の flake と、Ubuntu 26.04・Fedora 44・Fedora 45 のパッケージ（.deb・.rpm）で入れられるようになりました。

変換の動きは変わりません。

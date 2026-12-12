# libsekka — ビルド

[English version](build.en.md)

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

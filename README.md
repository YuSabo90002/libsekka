<div align="center">

<img src="docs/sekka.svg" width="112" alt="Sekka">

# libsekka

### 日本語入力に、モードはいらない。

[English version](README.en.md)

<img src="docs/demo.svg" width="760" alt="Neko、ga、PC/no、Ue、de、neTeru. を、それぞれ Ctrl-J で変換して「猫がPCの上で寝てる。」と打つ様子">

</div>

Kiyoka Nishiyama 作の [Sekka](https://github.com/kiyoka/sekka)（石火）の変換を、入力メソッドから
使うための Rust のライブラリです。C ABI で呼べます。日本語入力として使いたいときは、下の表から
お使いの環境のものを選んでください。

## Sekka のリポジトリ

| リポジトリ | 使うところ |
|---|---|
| [fcitx5-sekka](https://github.com/YuSabo90002/fcitx5-sekka) | Linux の fcitx5 |
| [ibus-sekka](https://github.com/YuSabo90002/ibus-sekka) | Linux の IBus（Ubuntu・Fedora の GNOME など） |
| [windows-sekka](https://github.com/YuSabo90002/windows-sekka) | Windows |
| [libsekka](https://github.com/YuSabo90002/libsekka) | 上の3つが使う変換ライブラリ |

## こう打ちます

日本語も英語も、切り替えずにそのまま打ちます。日本語にしたいところで Ctrl-J を押すだけです。

- **モードが無い。** 「いま、日本語入力だっけ？」と確かめることがなくなります。`PC` のような英字は、打った
  とおりに入ります。
- **大文字で漢字になる。** 漢字にしたい語は最初の文字を、送り仮名のある語は送り仮名の始まりを大文字にします。

  | 打鍵 | 結果 |
  |---|---|
  | `kanji` Ctrl-J | かんじ |
  | `Kanji` Ctrl-J | 漢字 |
  | `kanJi` Ctrl-J | 感じ |

- **区切りは自分で決める。** 語ごとに変換するので、変換の後で文節を直すことがありません。
- **打ち間違えても見つかる。** `Nihogno` と打っても「日本語」が出ます。

続きは [Sekka の使い方](docs/usage.md) にあります。

## Sekka の変換モデル

ローマ字入力の**大文字の位置**が変換の種類を決めます。

| 入力 | 変換 | 結果 |
|---|---|---|
| `kanji` | 全小文字 → ひらがなのまま | かんじ |
| `Kanji` | 先頭大文字 → 漢字変換 | 漢字 |
| `kanJi` | 途中大文字 → 送り仮名付き変換 | 感じ |
| `OkonaU` | 先頭＋末尾大文字 → 送り仮名マーカー | 行う |
| `2023` | 数字のみ → 4候補固定 | ２０２３ / 2023 / 二〇二三 / 二千二十三 |
| `2023nen` | 数字で始まる → 数字入りの語 | ２０２３年 / 2023年 / 二千二十三年 / … |
| `Dai3kai` | 大文字入りなら数字はどこでもよい | 第３回 / 第3回 / 第三回 / … |
| `desu.` | 記号もローマ字と同じ | です。 |

候補の検索は4段構造で、本家に準拠しています。

1. 完全一致
2. Jaro-Winkler 類似度 1.0（ローマ字同士）
3. SymSpell（かな同士の編集距離 ≤ 1）
4. Jaro-Winkler 類似度 0.94 以上

これにより `Nihogno`（タイプミス）や `Konnitiha`（訓令式）からも意図した語が見つかります。

接頭辞・接尾辞は SKK 辞書と同じく `>` 付きの読みで引きます（`chou>` → 超、`>teki` → 的）。`>` を含む読みには
あいまい検索をかけません。`>` を含まない普通の変換には、接頭辞・接尾辞の読みにしか無い語は出ません。

## 構成

- 不変マスター辞書フォーマット: 単一ファイル・読み取り専用 mmap・キー順ソート＋二分探索。
  ローマ字プレフィックス索引と SymSpell 削除バリアント索引を同梱しています（`FORMAT_VERSION = 2`）。
  SKK-JISYO.L 全体で 175,789 キー / 約 36.6 MB。
- ユーザー辞書: sled バックエンド。確定した候補に「最後に選んだ」通し番号を記録し、次の変換で各段（完全一致／あいまい一致）の中で最後に選んだ語を先頭に並べます（MRU）。単語登録も同じ記録を使います。
- 変換処理中に外部サーバーと通信しません（本家の sekka-server 相当の機能はありません）。

## ドキュメント

- [Sekka の使い方](docs/usage.md) — 変換・候補の選び方・記号・単語登録など、どの入力メソッドでも同じ操作
- [インストール](docs/install.md) — Nix・NixOS、Cachix、Debian 系・Red Hat 系のパッケージ、パッケージの無い版
- [ビルド](docs/build.md) — ソースからのビルドと辞書の生成
- [C ABI](docs/c-abi.md) — 入力メソッドから呼ぶ関数
- [更新の注意（0.5.0）](docs/upgrade.md) — 0.4.0 以前からの更新
- [変更点](CHANGELOG.md) — 版ごとの変更点

## ライセンス

GPL-3.0-or-later です。詳細は [LICENSE](LICENSE) にあります。

本家 Sekka（<https://github.com/kiyoka/sekka>、master @ `0f73ee9`、2026-09-23 取得）から
移植した部分があります。該当ファイルには SPDX ヘッダで Kiyoka Nishiyama の著作権表示と
移植元を明記しています。

- `src/kana_romaji.rs` — `emacs/sekka-jarowinkler.el`（かな→ヘボン式ローマ字表の全文転記）
- `src/fuzzy.rs` — `emacs/sekka-jarowinkler.el`、`emacs/sekka-tests.el`
- `src/roman_index.rs` — `emacs/sekka-jarowinkler.el`、`emacs/sekka-jisyo.el`
- `src/symspell.rs` — `emacs/sekka-symspell.el`
- `src/candidate.rs` — `emacs/sekka-sharp-number.el`、`emacs/sekka-tests.el`
- `src/conversion.rs` — `emacs/sekka-henkan.el`

上記以外のファイルはコードを移植していません。変換の挙動は本家を手本にしているが、意図して本家から変えた所があります（例: 0.11.0 からの、SymSpell の段の中の候補の並べ方）。

辞書データ（SKK-JISYO.L、<https://github.com/skk-dev/dict>）は GPL-2.0 以降であり、
本リポジトリには含まれません。`sekka-dict-tool` が生成する `master-dict.db` はその派生物です。
配布する場合は SKK-JISYO.L のライセンスに従ってください。

<p align="center"><img src="docs/sekka.svg" width="128" alt="Sekka"></p>

# libsekka

日本語かな漢字変換ライブラリ（Rust）。[Sekka](https://github.com/kiyoka/sekka)（石火、
Kiyoka Nishiyama 作）の変換モデルを実装し、C ABI を通じて入力メソッドから利用できる。

[English version](README.en.md)

## Sekka のリポジトリ

| リポジトリ | 使うところ |
|---|---|
| [fcitx5-sekka](https://github.com/YuSabo90002/fcitx5-sekka) | Linux の fcitx5 |
| [ibus-sekka](https://github.com/YuSabo90002/ibus-sekka) | Linux の IBus（Ubuntu・Fedora の GNOME など） |
| [windows-sekka](https://github.com/YuSabo90002/windows-sekka) | Windows |
| [libsekka](https://github.com/YuSabo90002/libsekka) | 上の3つが使う変換ライブラリ |

## Sekka の変換モデル

ローマ字入力の**大文字の位置**が変換の種類を決める（モード切替のキーを持たない）。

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

候補の検索は4段構造で、本家に準拠する。

1. 完全一致
2. Jaro-Winkler 類似度 1.0（ローマ字同士）
3. SymSpell（かな同士の編集距離 ≤ 1）
4. Jaro-Winkler 類似度 0.94 以上

これにより `Nihogno`（タイプミス）や `Konnitiha`（訓令式）からも意図した語に到達する。

接頭辞・接尾辞は SKK 辞書と同じく `>` 付きの読みで引く（`chou>` → 超、`>teki` → 的）。`>` を含む読みには
あいまい検索をかけず、`>` を含まない普通の変換には、接頭辞・接尾辞の読みにしか無い語は出ない。

打ち方の全体は [Sekka の使い方](docs/usage.md) にある。

## 構成

- 不変マスター辞書フォーマット: 単一ファイル・読み取り専用 mmap・キー順ソート＋二分探索。
  ローマ字プレフィックス索引と SymSpell 削除バリアント索引を同梱する（`FORMAT_VERSION = 2`）。
  SKK-JISYO.L 全体で 175,789 キー / 約 36.6 MB。
- ユーザー辞書: sled バックエンド。確定した候補に「最後に選んだ」通し番号を記録し、次の変換で各段（完全一致／あいまい一致）の中で最後に選んだ語を先頭に並べる（MRU）。単語登録も同じ記録を使う。
- 変換処理中に外部サーバーへ通信しない（本家の sekka-server 相当の機能は持たない）。

## ドキュメント

- [Sekka の使い方](docs/usage.md) — 変換・候補の選び方・記号・単語登録など、どの入力メソッドでも同じ操作
- [インストール](docs/install.md) — Nix・NixOS、Cachix、Debian 系・Red Hat 系のパッケージ、パッケージの無い版
- [ビルド](docs/build.md) — ソースからのビルドと辞書の生成
- [C ABI](docs/c-abi.md) — 入力メソッドから呼ぶ関数
- [更新の注意（0.5.0）](docs/upgrade.md) — 0.4.0 以前からの更新
- [変更点](CHANGELOG.md) — 版ごとの変更点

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

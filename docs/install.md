# libsekka — インストール

[English version](install.en.md)

## インストール

ビルド済みのものは Linux の x86_64 向けだけで、Nix（flake）か、GitHub Release の .deb・.rpm で
入れる。fcitx5 で Sekka を使うときは、アドオンの
[fcitx5-sekka](https://github.com/YuSabo90002/fcitx5-sekka) を入れれば libsekka も一緒に入る
（入れ方は fcitx5-sekka の `docs/install.md` のインストールの節）。ここでは libsekka 単体の入れ方を書く。

### Nix・NixOS

このリポジトリの flake の `packages.x86_64-linux.default` が libsekka を出す
（`lib/libsekka.so.0.15`、`lib/pkgconfig/sekka.pc`、`include/sekka/sekka.h`、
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
`i18n.inputMethod.fcitx5.addons` に入れる（設定例は fcitx5-sekka の `docs/install.md`）。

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

ほかのディストリでは、[ビルド](build.md#ビルド)の節のとおりソースからビルドする。

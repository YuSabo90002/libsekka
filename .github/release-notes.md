libsekka is the Sekka kana-kanji conversion library (shared library, C header, pkg-config file `sekka.pc` and the `sekka-dict-tool` command). It is licensed under GPL-3.0-or-later.

## Packages

The attached packages are built for x86_64 only, each inside the official container of its release, against that release's own libraries.

| Distribution | Package |
|---|---|
| Ubuntu 26.04 LTS | `libsekka_<version>-1.ubuntu26.04_amd64.deb` |
| Fedora 44 | `libsekka-<version>-1.fc44.x86_64.rpm` |
| Fedora 45 | `libsekka-<version>-1.fc45.x86_64.rpm` |

Install the one for your release, for example:

```sh
sudo apt install ./libsekka_<version>-1.ubuntu26.04_amd64.deb   # Ubuntu 26.04 LTS
sudo dnf install ./libsekka-<version>-1.fc44.x86_64.rpm          # Fedora 44
```

The packages are not signed and are not served from a package repository, so updates are not delivered automatically. Check the downloads against the attached `SHA256SUMS` before installing:

```sh
sha256sum -c --ignore-missing SHA256SUMS
```

To use Sekka with fcitx5, also install, from the fcitx5-sekka Releases, an fcitx5-sekka package that requires this version of libsekka. An fcitx5-sekka package depends on the version of libsekka it requires, or a later version within the same minor version (for example, an fcitx5-sekka that requires libsekka 0.13.0 accepts libsekka 0.13.0 or later and earlier than 0.14). The version numbers of libsekka and fcitx5-sekka are separate and do not always match; apt and dnf refuse a combination outside the required range. A newer libsekka within the same minor version (a patch version) can replace an installed libsekka alone.

## Releases without a package

No package is provided for these releases. fcitx5-sekka needs fcitx5 5.1.13 or later, and the library is packaged only where the addon can be packaged:

- Debian 13 (trixie) and Debian 12 (bookworm): their fcitx5 is older than 5.1.13.
- Ubuntu 24.04 LTS and Ubuntu 22.04 LTS: their fcitx5 is older than 5.1.13.
- RHEL 8, 9 and 10 (including EPEL): no fcitx5 packages are available.
- Any architecture other than x86_64.

On other distributions whose fcitx5 is 5.1.13 or later (for example Arch Linux, openSUSE Tumbleweed or Debian testing), build from source as described in docs/build.md (https://github.com/YuSabo90002/libsekka/blob/master/docs/build.en.md). On Nix and NixOS, use the flake in this repository as described in docs/install.md (https://github.com/YuSabo90002/libsekka/blob/master/docs/install.en.md).

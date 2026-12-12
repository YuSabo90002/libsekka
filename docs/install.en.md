# libsekka — Installation

[日本語版 / Japanese version](install.md)

## Installation

Prebuilt binaries are provided for Linux on x86_64 only, through Nix (the flake) or as .deb and
.rpm packages on GitHub Releases. To use Sekka with fcitx5, install the addon,
[fcitx5-sekka](https://github.com/YuSabo90002/fcitx5-sekka), which brings libsekka with it (see
the installation section of fcitx5-sekka's `docs/install.md`). This section covers libsekka on its own.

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
`i18n.inputMethod.fcitx5.addons` (see fcitx5-sekka's `docs/install.md` for an example).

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

On other distributions, build from source as described in [Building](build.en.md#building).

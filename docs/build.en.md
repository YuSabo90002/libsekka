# libsekka — Building

[日本語版 / Japanese version](build.md)

## Building

Run these from the root of the libsekka repository (checkout):

```sh
cargo build --release
cargo test
```

Use [cargo-c](https://github.com/lu-zero/cargo-c) to produce the C ABI shared library and
`sekka.pc`:

```sh
cargo cinstall --release --prefix=/usr --libdir=lib
```

## Generating a dictionary

`sekka-dict-tool` converts the SKK dictionary format into the immutable master dictionary
format. The input encoding is auto-detected (UTF-8, then EUC-JP). Run these from the root of
the libsekka repository (checkout):

```sh
cargo build --release --bin sekka-dict-tool
./target/release/sekka-dict-tool convert SKK-JISYO.L --output master-dict.db
```

The output is mode 0444 (read-only). Rewriting the master dictionary while it is mmapped
takes the whole process down with SIGBUS, so it must never be placed at a writable path.

Use `dump` to inspect the contents of a user dictionary (it cannot run while fcitx5 has the
same dictionary open, because of sled's exclusive lock):

```sh
./target/release/sekka-dict-tool dump ~/.local/share/fcitx5/sekka/user-dict.db
```

The output is three tab-separated columns: reading, word, and the sequence number of the
last selection. `dump` neither migrates nor rewrites the dictionary, so dumping a 0.4.0 (or
earlier) dictionary as it is shows 0 in every third column. The output contains your input
history (readings and words) in plain text, so do not paste it into a shared place.

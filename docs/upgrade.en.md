# libsekka — Upgrading

[日本語版 / Japanese version](upgrade.md)

## Upgrading to 0.5.0

In 0.5.0 learning changed from a selection count (up to 0.4.0) to most-recently-selected
order. The user dictionary format changed with it, so read this before you update.

- **The migration happens once, automatically.** A 0.4.0 (or earlier) user dictionary is
  migrated to the new format on the first start of 0.5.0, and the order of the candidates for
  each reading is preserved. The migration prints nothing.
- **Downgrading is not supported.** A user dictionary in the new format cannot be read by a
  0.4.0 (or earlier) binary. If you go back to 0.4.0 or earlier, for example by rolling back a
  NixOS generation, the user dictionary lives outside the Nix store and stays in the new
  format, so learning and the words you registered stop working.
- **No backup copy is made automatically.** Nothing is saved before the migration, so before
  updating to 0.5.0, quit fcitx5 and copy `user-dict.db` by hand:

  ```sh
  cp -a ~/.local/share/fcitx5/sekka/user-dict.db ~/.local/share/fcitx5/sekka/user-dict.db.0.4.0-backup
  ```

  If you set `XDG_DATA_HOME`, use `$XDG_DATA_HOME/fcitx5/sekka/`; if you changed the user
  dictionary path in the settings, use `user-dict.db` at that path. To go back to 0.4.0 or
  earlier, quit fcitx5, move the new-format `user-dict.db` aside, and restore the copy under
  the original name. Without the copy, learning and registered words are not available. The
  copy also holds your input history in plain text, so do not leave it in a shared place.
- **The master dictionary is incompatible in one direction too.** A `master-dict.db` built
  with the 0.4.0 `sekka-dict-tool` is read by 0.5.0 as it is, so you do not need to rebuild
  it. A `master-dict.db` rebuilt with the 0.5.0 `sekka-dict-tool convert` cannot be read by a
  0.4.0 (or earlier) binary (a lookup returns only the generated candidates such as hiragana
  and katakana). When you go back to 0.4.0 or earlier, use a `master-dict.db` built with the
  0.4.0 tool.

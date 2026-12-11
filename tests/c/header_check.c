/*
 * Syntax and type check of the installed C header (include/sekka/sekka.h).
 *
 * It is compiled with `cc -std=c11 -Wall -Wextra -Werror -fsyntax-only` against the header
 * that `cargo cinstall` installs, and is never linked. It uses the type and constant names
 * that the libsekka README documents, so it fails to compile if cbindgen emits them under
 * any other name (for example SekkaSekkaContextFfi or SekkaSEKKA_DICT_OK).
 */
#include <sekka/sekka.h>

int main(void) {
  SekkaContextFfi *ctx = sekka_context_new();
  SekkaDictionaryFfi *dict = sekka_user_dict_new(NULL, NULL);
  int status = SEKKA_DICT_OK + SEKKA_PREEDIT_EMPTY;
  uint32_t keysym = 0;
  uint32_t modifiers = 0;
  status += sekka_key_from_string("Control+j", &keysym, &modifiers);
  status += sekka_context_set_release_forward_as_text(ctx, 1);
  sekka_free_dictionary(dict);
  sekka_context_free(ctx);
  return status;
}

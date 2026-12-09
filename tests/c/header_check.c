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
  sekka_free_dictionary(dict);
  sekka_context_free(ctx);
  return status;
}

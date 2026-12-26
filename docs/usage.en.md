# Using Sekka

[日本語版 / Japanese version](usage.md)

Sekka is a Japanese input method with no input modes to switch between. You type letters as they
are, and press Ctrl-J where you want Japanese. Everything on this page works the same way in the
fcitx5, IBus and Windows versions.

Chapters 1 to 4 cover everyday typing. Read the later chapters when you need them.

1. [Try it first](#1-try-it-first)
2. [Converting](#2-converting)
3. [Choosing another candidate](#3-choosing-another-candidate)
4. [Hiragana, katakana and letters](#4-hiragana-katakana-and-letters)
5. [Symbols and numbers](#5-symbols-and-numbers)
6. [Prefixes and suffixes](#6-prefixes-and-suffixes)
7. [Narrowing the candidates with a hint](#7-narrowing-the-candidates-with-a-hint)
8. [Registering and deleting words](#8-registering-and-deleting-words)
9. [Pressing Shift less](#9-pressing-shift-less)
10. [Key reference](#10-key-reference)
11. [The finer rules](#11-the-finer-rules)

The keys can be changed in the settings of each version. This page uses the default keys.

## 1. Try it first

Select Sekka somewhere you can type text, such as a text editor, and type the following.

| Type | Result |
|---|---|
| `Nihongo` Ctrl-J | 日本語 |
| `desu` Ctrl-J | です |
| `kanJi` Ctrl-J | 感じ |

- For a word you want in kanji, make **the first letter uppercase**.
- Where hiragana is fine, type everything in lowercase.
- For a word with okurigana, make **the letter where the okurigana starts uppercase** (感**じ** → `kanJi`).

A converted word is committed when you simply go on typing. `Nihongo` Ctrl-J followed by `desu.`
Ctrl-J gives 日本語です。 To type English, do not press Ctrl-J: type the word and press Space or
Enter, and it goes in exactly as typed.

## 2. Converting

### The position of the uppercase letters decides

| Type | Result | |
|---|---|---|
| `kanji` Ctrl-J | かんじ | all lowercase: hiragana |
| `Kanji` Ctrl-J | 漢字 | uppercase at the start: kanji |
| `kanJi` Ctrl-J | 感じ | uppercase in the middle: a word with okurigana |
| `OkonaU` Ctrl-J | 行う | the first letter may be uppercase too |

Typos and Kunrei-shiki spellings still find words with a close reading (`Nihogno` → 日本語,
`Konnitiha` → 今日は).

### From converting to committing

Ctrl-J turns the romaji into the word that fits best (the first candidate). It is not committed yet.

- **If it is right, just go on typing.** The next character commits it. Space and Enter commit it
  too, and the key itself also goes in (a space for Space, a newline for Enter).
- **If it is wrong, press Ctrl-J again.** The list of candidates appears
  ([chapter 3](#3-choosing-another-candidate)).
- **If you mistyped, press BackSpace.** The romaji comes back with its last character deleted.

Sekka remembers the words you commit and offers them first the next time you convert the same
reading.

### Seeing the result before you press

While you type romaji, the word that Ctrl-J would give right now is shown in small text, like
`日本語`. Use it to judge whether to press.

## 3. Choosing another candidate

Press Ctrl-J once more right after converting, and the candidate window opens. The candidates are
labeled `a` `s` `d` `f` `j` `k` `l`: **press the label key of the one you want**.

| Key | Action |
|---|---|
| a label key | commit that candidate |
| Ctrl-J, Ctrl-N | next page |
| Ctrl-P | previous page |
| Enter | commit the selected candidate and insert a newline |
| Esc, Ctrl-G | stop and go back to the word shown before the window opened |
| BackSpace | go back to the romaji and delete its last character |

You can also click a candidate with the mouse.

Space does not move to the next candidate. It commits the selected candidate and adds a space
after it.

The label keys (1 to 10 of them) and whether the candidates are laid out vertically or
horizontally can be changed in the settings.

## 4. Hiragana, katakana and letters

When you want something other than kanji, press one of these keys instead of Ctrl-J. They also
work right after converting and while the candidate window is open.

| Key | Characters | For `Kanji` |
|---|---|---|
| Ctrl-U | hiragana | かんじ |
| Ctrl-I, Ctrl-K | katakana | カンジ |
| Ctrl-L | half-width letters | Kanji |
| Ctrl-E | full-width letters | Ｋａｎｊｉ |

While the candidate window is open, Ctrl-A goes back to the kanji candidates.

### Japanese right after letters

Type `/` between the letters and the Japanese. The part before `/` is committed as it is and only
the part after it is converted. The `/` itself disappears.

| Type | Result |
|---|---|
| `Linux/Nihongo` Ctrl-J | Linux日本語 |
| `and/or` Space | and/or (without Ctrl-J, the `/` goes in too) |

## 5. Symbols and numbers

### Symbols

Symbols can be typed as part of the romaji. The spellings follow SKK (ddskk).

| Type | Result |
|---|---|
| `desu.` Ctrl-J | です。 |
| `KaKu.` Ctrl-J | 書く。 |
| `matte...` Ctrl-J | まって… |
| `[ka]` Ctrl-J | 「か」 |
| `soudesuz(waraiz)` Ctrl-J | そうです（わらい） |
| `jonz,sumisu` Ctrl-I | ジョン・スミス |

| Keys | Symbol | | Keys | Symbol |
|---|---|---|---|---|
| `.` `,` | 。 、 | | `z[` `z]` | 『 』 |
| `?` `!` | ？ ！ | | `z(` `z)` | （ ） |
| `:` `;` | ： ； | | `z{` `z}` | 【 】 |
| `[` `]` | 「 」 | | `z*` | ※ |
| `..` | ‥ | | `zh` `zj` `zk` `zl` | ← ↓ ↑ → |
| `...` `z.` | … | | `z@` | ◎ |
| `z,` | ・ | | `z:` | ゜ |
| `z-` | 〜 | | `zn` | ー |

For a circled number, type `c` and a digit.

| Keys | `c1` | `c2` | `c3` | `c4` | `c5` | `c6` | `c7` | `c8` | `c9` | `c0` |
|---|---|---|---|---|---|---|---|---|---|---|
| Symbol | ① | ② | ③ | ④ | ⑤ | ⑥ | ⑦ | ⑧ | ⑨ | ⑩ |

`(` `)` `{` `}` `*` stay half-width even when converted.

**To put a symbol next to a kanji word, convert the symbol separately.** A word that starts with an
uppercase letter is taken as one reading, symbols included. A word with okurigana (`KaKu.`) can be
typed together with its symbol.

| Type | Result |
|---|---|
| `Nihongo` Ctrl-J `.` Ctrl-J | 日本語。 |
| `[` Ctrl-J `Kagi` Ctrl-J `]` Ctrl-J | 「鍵」 |

### Numbers

| Type | Result | Other candidates |
|---|---|---|
| `2023` Ctrl-J | ２０２３ | 2023, 二〇二三, 二千二十三 |
| `2023nen` Ctrl-J | ２０２３年 | 2023年, 二千二十三年 and others |
| `Dai3kai` Ctrl-J | 第３回 | 第3回, 第三回 and others |

A word that starts with a digit becomes kanji even in lowercase.

## 6. Prefixes and suffixes

Characters that attach to a word, such as 超 (before) and 的 (after), are typed with `>`. Put the
`>` on the side that joins the word.

| Type | Result |
|---|---|
| `chou>` Ctrl-J `Nouryoku` Ctrl-J | 超能力 |
| `Nihon` Ctrl-J `>teki` Ctrl-J | 日本的 |

The prefix or suffix is converted separately from the word. If the first candidate is not the one
you want, press Ctrl-J again and choose, as usual.

## 7. Narrowing the candidates with a hint

When many words share a reading, type `;` and **another reading of the kanji** to narrow the
candidates.

| Type | Result |
|---|---|
| `Kandou;aida` Ctrl-J | 間道 (of the words read かんどう, the one with 間, which is also read あいだ) |
| `Wa;heiwa` Ctrl-J | 和 (of the words read わ, the one that shares a character with 平和) |

You can also narrow after converting. When `Kandou` Ctrl-J gives 感動, go on with `;aida` Ctrl-J to
get 間道. It works the same while the candidate window is open. To stop halfway, press Esc or
Ctrl-G, and the word shown before the `;` comes back.

When no word matches, you get the same candidates as without the hint. Only words that start with an
uppercase letter and have no okurigana can take a hint.

## 8. Registering and deleting words

### Registering

When the word you want is not among the candidates, press **Ctrl-R** right after converting or while
the candidate window is open.

1. The reading and 「登録」 (register) appear.
2. Type the word, converting as usual. You may convert it in as many pieces as you like.
3. Press Enter to register it; the word also goes into the application. To cancel, press Esc or
   Ctrl-G.

The registered word becomes the first candidate the next time you convert the same reading.

Within the word you are typing, ←, →, Home and End move the cursor. BackSpace and Delete delete one
character at a time.

Words with okurigana can be registered too. If you start from `ShiraBeru`, the reading is shown as
しら*べる. Type 調べる and register it, and `ShiraBe` and `ShiraBeta` give 調べ and 調べた as well.

### Deleting

Delete an unwanted candidate with **Ctrl-X**.

1. Right after converting, it applies to the word shown. If the candidate window is open, press the
   label key of the candidate to delete next.
2. You are asked 「辞書から消す？」 (delete from the dictionary?). Press Enter to delete, or Esc or
   Ctrl-G to cancel.

Deleting does not commit the word, and you can go on with the remaining candidates. A word deleted
by mistake comes back when you register it again with Ctrl-R.

## 9. Pressing Shift less

If pressing Shift for the uppercase letters is a burden, you can turn on either of these in the
settings. Both are off at first.

### SandS

Space takes the place of Shift. Letters typed while you hold Space are uppercase, and pressing and
releasing Space alone inserts a space.

| Type | Result |
|---|---|
| hold Space and type `k`, release it, then `anji` Ctrl-J | 漢字 |

Holding Space down does not repeat the space.

### Sticky shift

Press the key you chose, and the next letter becomes uppercase. You do not have to press them at the
same time. For example, with `;`:

| Type | Result |
|---|---|
| `;` `kanji` Ctrl-J | 漢字 |
| `;` `;` | ; |

The hints of [chapter 7](#7-narrowing-the-candidates-with-a-hint) also use `;` by default. To use
both, change one of them to another key. If both use the same key, sticky shift wins and hints are
not available.

## 10. Key reference

"Commit and pass" means that the text shown is committed and the key then goes to the application.
For Enter, a newline goes in as well.

| Key | While typing romaji | Right after converting | While the candidate window is open |
|---|---|---|---|
| Ctrl-J | convert | open the candidate window | next page |
| letters, digits | go on typing | commit, then start the next input | a label key commits its candidate; others commit, then start the next input |
| Space | commit, add a space | commit, add a space | commit, add a space |
| Enter, Ctrl-M | commit and pass | commit and pass | commit and pass |
| Esc, Ctrl-G | commit and pass | commit and pass | back to the word shown before the window opened |
| BackSpace | delete one character | back to the romaji, delete one character | back to the romaji, delete one character |
| Ctrl-N, Ctrl-P | commit and pass | commit and pass | next page, previous page |
| Ctrl-U, Ctrl-I, Ctrl-K, Ctrl-L, Ctrl-E | change to those characters | change to those characters | select the candidate in those characters |
| Ctrl-A | commit and pass | commit and pass | select the kanji candidate |
| Ctrl-R | commit and pass | start registering | start registering |
| Ctrl-X | commit and pass | delete the word shown | pick the candidate to delete |
| `;` (hint) | go on typing | back to the romaji to type a hint | back to the romaji to type a hint |
| `/` | commit what comes before and separate | commit, then `/` goes in | commit, then `/` goes in |
| Tab, arrows, other Ctrl keys | commit and pass | commit and pass | commit and pass |

When you have typed nothing, the Ctrl keys listed here, Enter, Esc, BackSpace, Space and the arrows
go straight to the application.

## 11. The finer rules

Look here when something behaves differently from what you expected.

### Uppercase letters and okurigana

- When no kana has been completed before the second uppercase letter, that letter is taken as
  lowercase. `KAnji` and `SHIneru`, where Shift was held too long, are the same as `Kanji` and
  `Shineru`. A lone `n` counts the same way (`NAka` is `Naka`).
- If there is a kana before it, it starts the okurigana (`AU` → 合う).
- In a word with a small っ, which of the two same letters is uppercase decides the side the っ goes to.
  The first one puts it in the okurigana (`KaTta` → 買**った**). The second one puts it in the reading of
  the kanji (`NesSuru` → ねっ + する → 熱**する**).
- `kAnji`, which starts in lowercase, is not treated this way.
- The letters you typed do not change. Turning `KAnji` into letters with Ctrl-L gives `KAnji`.
- Type ゐ with `yi` or `wyi` and ゑ with `wye`. `wi` and `we` are うぃ and うぇ.

### The word shown before you press

- While a consonant waits for its vowel, the previous word stays. If you pause for about 0.4
  seconds, it changes to what Ctrl-J would give right now.
- Nothing is shown when only the width of the letters would change (`the`, `return` and so on), nor
  right after converting, while the candidate window is open or while registering a word.

### The candidate window

- After the last page comes the first, and before the first page comes the last. With a single page,
  its first candidate is selected.
- Moving between pages commits nothing. Esc after moving still goes back to the word shown before
  the window opened.
- The label key of a position with no candidate does nothing.
- Uppercase letters are not labels, including letters made uppercase by SandS or sticky shift. They
  commit the selected candidate and start the next input.
- A word committed from the candidate window goes to the application at once, so a Ctrl-J right after
  it does not choose again.
- Lowercase letters, digits and symbols can be labels. While the candidate window is open, a symbol
  used as a label chooses a candidate before it acts as the hint or sticky shift key. While the
  window is closed, it works as usual.

### Hiragana, katakana and letters

- When there is no candidate in the characters you asked for, nothing changes.
- If you change the characters right after converting and then press Ctrl-J, the candidate window
  opens with the changed candidate selected.
- Hiragana and katakana chosen this way are not remembered.
- Ctrl-U and the others do not reach the application while you are typing romaji. To use Ctrl-U in a
  terminal, for example, commit first with Space or the like.
- A `/` typed when you have typed nothing goes in as `/`.

### Symbols

- When you convert a symbol alone, other candidates are available too (`[` → 「, 『, 【, 〔 and so
  on). Choosing one does not change the first candidate of the next time.
- When characters that cannot become kana are mixed in, `.` and `,` do not become 。 and 、
  (`3.14` Ctrl-J → ３．１４).
- Without Ctrl-J, symbols go in half-width, exactly as typed (`foo(bar)`).
- To put a half-width parenthesis before a kanji word, separate them with `/` (`(/Nihongo` Ctrl-J →
  (日本語).
- A symbol used as the hint or sticky shift key works as that key first.
- Type the spellings that start with `z` and `c` in lowercase.
- Differences from ddskk:
  - ・ is `z,`, not `z/`, because `/` is the separator.
  - `!` becomes the full-width ！.
  - `..`, `...` and the circled numbers do not exist in ddskk.
  - `z;` (゛), `zL` (⇒), `z` and Space (a full-width space) and `z0` (○) are not available.

### Prefixes and suffixes

- Typing `>` commits the word shown until then.
- Without converting, `>` goes in as a character (`a>b`). The full-width ＞ is not a marker.
- Suffixes with okurigana cannot be converted. Prefixes and suffixes cannot be registered with
  Ctrl-R.

### Hints

- What remains are the candidates that share at least one character with a word whose reading is
  exactly the hint. Kana count as characters too. The order does not change and no candidate is
  added.
- Uppercase and lowercase make no difference in a hint (`Kandou;Aida` is the same as `Kandou;aida`).
- In these cases nothing is narrowed and you get the same candidates as without the hint: no
  candidate shares a character, the reading of the hint is not in the dictionary, the hint is empty
  (`Kandou;`) or half-typed (`Kandou;aid`), or there are two `;` (`Kandou;ai;da`).
- In a word that cannot take a hint, `;` is an ordinary character: words that start in lowercase
  (`kandou;aida`), have okurigana (`OkonaU;aida`), start with a digit (`12;34`) or have no kana in
  the reading (`K;aida`). The same goes for suffixes. A `;` typed right after converting such a word
  commits it and then goes in.
- Only the part before `;` is used as the reading to remember and to register. Ctrl-U, Ctrl-I and
  Ctrl-K also use only the part before `;`. Ctrl-L alone gives `Kandou;aida` as typed.
- A hint typed after converting can be deleted one character at a time with BackSpace. Once the `;`
  is deleted too, you are back to ordinary romaji input.
- In a word separated with `/` (`Linux/Nihongo`), the `Linux` already committed does not come back.
- If you switch input methods while typing a hint after converting, the word shown before the `;` is
  committed. If you move to another application, nothing is committed.
- The hint key can be any symbol except `-`, `/` and `>`, which have other uses. Leave it empty to do
  without hints.

### Registering words

- Press Ctrl-R while typing the word to register, and you can register a word inside it first. There
  is no limit to how deep this goes.
- The part you are typing or converting right now is underlined.
- The keys for hiragana, katakana and letters and the labels of the candidate window work here too.
  Enter in the candidate window puts the selected candidate in and finishes the registration.
- If you press an arrow key or the like in the middle of a conversion, the word shown goes in first
  and then the cursor moves.
- Moving to another application ends the registration without registering anything.
- For a word with okurigana, only the part without the okurigana is registered. Whether you type
  調べる, 調べ or 調, 調 is registered.

### Deleting from the dictionary

- Only words in the dictionary can be deleted. Hiragana, katakana and letters made by the conversion
  cannot.
- Words that Sekka remembered or that you registered are removed from the user dictionary. For words
  of the original dictionary (the master dictionary), the dictionary is left as it is and the word is
  marked so that it no longer appears. Older versions of Sekka that cannot read the mark show it
  again.
- While 「辞書から消す？」 is shown, only Enter, Ctrl-M, Esc and Ctrl-G work. While you pick the
  candidate to delete, you can also move between pages.
- When no candidate remains, the romaji comes back.
- Ctrl-X does nothing while you are registering a word.

### SandS and sticky shift

- Only letters become uppercase. Digits and symbols do not change.
- If you type something other than a letter while holding Space with SandS, that key works as usual,
  and releasing Space inserts no space.
- Space pressed together with Shift, Ctrl, Alt or Super is not SandS.
- When Space is the conversion key, pressing and releasing it alone converts.
- The sticky shift key can be any symbol, but not a letter, a digit or Space.
- After you press the sticky shift key, its symbol is shown provisionally until you type the next key.
- If you type a digit, a symbol, Enter or the like after the sticky shift key, its symbol goes in
  first and then the key works (`;` `1` → ;1).
- BackSpace after the sticky shift key only cancels it and deletes nothing. Moving to another
  application cancels it too.

### Typing with Alt held down (Linux versions only)

In the fcitx5 and IBus versions, a character key typed with Alt while Sekka is active goes in as the
character without Alt. If a word is being converted, that word is committed and the character follows
it. This means that application shortcuts combining Alt with a character key are not available.
Alt with Enter, Tab, the arrows and the like, and Alt together with Ctrl or Super, reach the
application.

The Windows version does not have this feature.

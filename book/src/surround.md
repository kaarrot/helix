## Surround

Helix includes built-in functionality similar to [vim-surround](https://github.com/tpope/vim-surround).
The keymappings have been inspired from [vim-sandwich](https://github.com/machakann/vim-sandwich):

![Surround demo](https://user-images.githubusercontent.com/23398472/122865801-97073180-d344-11eb-8142-8f43809982c6.gif)

| Key Sequence                            | Action                                         |
| --------------------------------------- | ---------------------------------------------- |
| `ms<char>` (after selecting text)       | Add surround characters to selection           |
| `mS<chars><esc>` (after selecting text) | Add mirrored delimiters live around selection  |
| `mr<char_to_replace><new_char>`         | Replace the closest surround characters        |
| `md<char_to_delete>`                    | Delete the closest surround characters         |

You can use counts to act on outer pairs.

`mS` enters live mirrored surround mode right in the buffer, placing cursors at
both inner edges of each selection. Typed characters are mirrored on both sides
(pairing brackets like `(`/`[`/`{`/`<` and reversing compound sequences such as
`mS/* <esc>` -> `/* text */`), Enter inserts the document's line ending on both
sides, Backspace removes the last pair, and Escape finishes in one undo step.

Surround can also act on multiple selections. For example, to change every occurrence of `(use)` to `[use]`:

1. `%` to select the whole file
2. `s` to split the selections on a search term
3. Input `use` and hit Enter
4. `mr([` to replace the parentheses with square brackets

Replacing and deleting surrounds operate on single-character pairs.


## Themes

To use a theme add `theme = "<name>"` to the top of your [`config.toml`](./configuration.md) file, or select it during runtime using `:theme <name>`.

Separate themes can be configured for light and dark modes. On terminals supporting [mode 2031 dark/light detection](https://github.com/contour-terminal/contour/blob/master/docs/vt-extensions/color-palette-update-notifications.md), the theme mode is detected from the terminal.

```toml
[theme]
dark = "catppuccin_frappe"
light = "catppuccin_latte"
## Optional. Used if the terminal doesn't declare a preference.
## Defaults to the theme set for `dark` if not specified.
# fallback = "catppuccin_frappe"
```

## Creating a theme

Create a file with the name of your theme as the file name (i.e `mytheme.toml`) and place it in your `themes` directory (i.e `~/.config/helix/themes` or `%AppData%\helix\themes` on Windows). The directory might have to be created beforehand.

> 💡 The names "default" and "base16_default" are reserved for built-in themes
> and cannot be overridden by user-defined themes.

### Overview

Each line in the theme file is specified as below:

```toml
key = { fg = "#ffffff", bg = "#000000", underline = { color = "#ff0000", style = "curl"}, modifiers = ["bold", "italic"] }
```

Where `key` represents what you want to style, `fg` specifies the foreground color, `bg` the background color, `underline` the underline `style`/`color`, and `modifiers` is a list of style modifiers. `bg`, `underline` and `modifiers` can be omitted to defer to the defaults.

To specify only the foreground color:

```toml
# Valid hex-color format is `#RGB` or `#RRGGBB`
# (each letter is a nibble)
key = "#ffffff"
```

If the key contains a dot `'.'`, it must be quoted to prevent it being parsed as a [dotted key](https://toml.io/en/v1.0.0#keys).

```toml
"key.key" = "#fff"
```

Color values must be either a [CSS hex RGB string](https://developer.mozilla.org/en-US/docs/Web/CSS/Reference/Values/hex-color) or a name declared in the [`palette`](#color-palettes).

> 💡 Note that Helix doesn't support transparency (alpha channel).

For inspiration, you can find the default `theme.toml`
[here](https://github.com/helix-editor/helix/blob/master/theme.toml) and
user-submitted themes
[here](https://github.com/helix-editor/helix/blob/master/runtime/themes).


## The details of theme creation

### Color palettes

It's recommended to define a palette of named colors, and refer to them in the
configuration values in your theme. To do this, add a table called
`palette` to your theme file:

```toml
"ui.background" = "white"
"ui.text" = "black"

[palette]
white = "#ffffff"
black = "#000000"
```

Keep in mind that the `[palette]` table includes all keys after its header,
so it should be defined after the normal theme options.

The default palette uses the terminal's default 16 colors, and the colors names
are listed below. The `[palette]` section in the config file takes precedence
over it and is merged into the default palette.

| Color Name      |
| ---             |
| `default`       |
| `black`         |
| `red`           |
| `green`         |
| `yellow`        |
| `blue`          |
| `magenta`       |
| `cyan`          |
| `gray`          |
| `light-red`     |
| `light-green`   |
| `light-yellow`  |
| `light-blue`    |
| `light-magenta` |
| `light-cyan`    |
| `light-gray`    |
| `white`         |

### Modifiers

The following values may be used as modifier, provided they are supported by
your terminal emulator.

| Modifier             |
| ---                  |
| `bold`               |
| `dim`                |
| `italic`             |
| `underlined`         |
| `slow_blink`         |
| `rapid_blink`        |
| `reversed`           |
| `hidden`             |
| `crossed_out`        |

> 💡 The `underlined` modifier is deprecated and only available for backwards compatibility.
> Its behavior is equivalent to setting `underline.style="line"`.

### Underline style

One of the following values may be used as a value for `underline.style`, providing it is
supported by your terminal emulator.

| Modifier       |
| ---            |
| `line`         |
| `curl`         |
| `dashed`       |
| `dotted`       |
| `double_line`  |


### Inheritance

Extend other themes by setting the `inherits` property to an existing theme.

```toml
inherits = "boo_berry"

# Override the theming for "keyword"s:
"keyword" = { fg = "gold" }

# Override colors in the palette:
[palette]
berry = "#2A2A4D"
```

### Rainbow

The `rainbow` key is used for rainbow highlight for matching brackets.
The key is a list of styles.

```toml
rainbow = ["#ff0000", "#ffa500", "#fff000", { fg = "#00ff00", modifiers = ["bold"] }]
```

Colors from the palette and modifiers may be used.

### Scopes

The following is a list of scopes available to use for styling:

#### Syntax highlighting

These keys match [tree-sitter scopes](https://tree-sitter.github.io/tree-sitter/3-syntax-highlighting.html#highlights).

When determining styling for a highlight, the longest matching theme key will be used. For example, if the highlight is `function.builtin.static`, the key `function.builtin` will be used instead of `function`.

This list is also the reference for the capture names used in `highlights.scm` queries (`@function`, `@type`, …) — see [Adding languages](./guides/adding_languages.md). When several captures cover the same text the **last** matching pattern in the file wins; when they sit on nested nodes the **innermost** node wins regardless of order, so capture the leaf you mean (put `@function` on the called identifier, not a node wrapping it). A method call is `@function.method`; a field access with no call is `@variable.other.member`.

We use a similar set of scopes as
[Sublime Text](https://www.sublimetext.com/docs/scope_naming.html). See also
[TextMate](https://macromates.com/manual/en/language_grammars) scopes.

- `attribute` - Class attributes, HTML tag attributes

- `type` - Types
  - `builtin` - Primitive types provided by the language (`int`, `usize`)
  - `parameter` - Generic type parameters (`T`)
  - `enum`
    - `variant` - Enum variants
- `constructor` - Constructors, struct/record literals, type names in value position

- `constant` (TODO: constant.other.placeholder for `%v`)
  - `builtin` Special constants provided by the language (`true`, `false`, `nil` etc)
    - `boolean`
  - `character`
    - `escape`
  - `numeric` (numbers)
    - `integer`
    - `float`

- `string` (TODO: string.quoted.{single, double}, string.raw/.unquoted)?
  - `regexp` - Regular expressions
  - `special`
    - `path`
    - `url`
    - `symbol` - Erlang/Elixir atoms, Ruby symbols, Clojure keywords

- `comment` - Code comments
  - `line` - Single line comments (`//`)
    - `documentation` - Line documentation comments (e.g. `///` in Rust)
  - `block` - Block comments (e.g. (`/* */`)
    - `documentation` - Block documentation comments (e.g. `/** */` in Rust)
  - `unused` - Unused variables and patterns, e.g. `_` and `_foo`

- `<severity>.<keyword>` - Task tags in comments, one scope per keyword like
  `info.todo` or `error.fixme`; see [Comment annotations](#comment-annotations)

- `variable` - Variables
  - `mutable` - Mutable variables (e.g. marked with `mut` in Rust)
  - `builtin` - Reserved language variables (`self`, `this`, `super`, etc.)
    - `mutable` - Mutable language variables (e.g. `mut self` in Rust)
  - `parameter` - Function parameters
    - `mutable` - Mutable function parameters (e.g. marked with `mut` in Rust)
  - `other`
    - `member` - Fields of composite data types (e.g. structs, unions)
      - `private` - Private fields that use a unique syntax (currently just ECMAScript-based languages)

- `label` - `.class`, `#id` in CSS, etc.

- `punctuation`
  - `delimiter` - Commas, colons
  - `bracket` - Parentheses, angle brackets, etc.
  - `special` - String interpolation brackets.

- `keyword`
  - `control`
    - `conditional` - `if`, `else`
    - `repeat` - `for`, `while`, `loop`
    - `import` - `import`, `export`
    - `return`
    - `exception`
  - `operator` - `or`, `in`
  - `directive` - Preprocessor directives (`#if` in C)
  - `function` - `fn`, `func`
  - `storage` - Keywords describing how things are stored
    - `type` - The type of something, `class`, `function`, `var`, `let`, etc.
    - `modifier` - Storage modifiers like `static`, `mut`, `const`, `ref`, etc.

- `operator` - `||`, `+=`, `>`

- `function` - Function definitions and calls
  - `public` - Public function definitions
  - `builtin` - Language built-in functions
  - `method` - Method definitions and calls (`obj.method()`)
    - `public` - Public method definitions
    - `private` - Private methods that use a unique syntax (currently just ECMAScript-based languages)
  - `macro` - Macro invocations (e.g. `println!` in Rust)
  - `special` (preprocessor in C)

- `tag` - Tags (e.g. `<body>` in HTML)
  - `builtin`

- `namespace` - Modules and namespaces (e.g. `std::collections`, package names)

- `special` - `derive` in Rust, bolded query-match in pickers (includes file explorer), etc.
See also [#2380]

- `markup`
  - `heading`
    - `marker`
    - `1`, `2`, `3`, `4`, `5`, `6` - heading text for h1 through h6
  - `list`
    - `unnumbered`
    - `numbered`
    - `checked`
    - `unchecked`
  - `bold`
  - `italic`
  - `strikethrough`
  - `link`
    - `url` - URLs pointed to by links
    - `label` - non-URL link references
    - `text` - URL and image descriptions in links
  - `quote`
  - `raw`
    - `inline`
    - `block`

- `diff` - version control changes
  - `plus` - additions
    - `gutter` - gutter indicator
  - `minus` - deletions
    - `gutter` - gutter indicator
  - `delta` - modifications
    - `moved` - renamed or moved files/changes
    - `conflict` - merge conflicts
    - `gutter` - gutter indicator

- `embedded` - Interpolated expressions embedded in a string template (`${…}`)

#### Interface

These scopes are used for theming the editor interface:

- `markup`
  - `normal`
    - `completion` - for completion doc popup UI
    - `hover` - for hover popup UI
  - `heading`
    - `completion` - for completion doc popup UI
    - `hover` - for hover popup UI
  - `raw`
    - `inline`
      - `completion` - for completion doc popup UI
      - `hover` - for hover popup UI


| Key                               | Notes                                                                                          |
| ---                               | ---                                                                                            |
| `ui.background`                   |                                                                                                |
| `ui.background.inactive`          | Background of unfocused document                                                               |
| `ui.background.separator`         | Picker separator below input line                                                              |
| `ui.cursor`                       |                                                                                                |
| `ui.cursor.normal`                |                                                                                                |
| `ui.cursor.insert`                |                                                                                                |
| `ui.cursor.select`                |                                                                                                |
| `ui.cursor.match`                 | Matching bracket etc. With a bar or underline cursor (insert mode, say) the bracket under the cursor gets it too |
| `ui.cursor.primary`               | Cursor with primary selection                                                                  |
| `ui.cursor.primary.normal`        |                                                                                                |
| `ui.cursor.primary.insert`        |                                                                                                |
| `ui.cursor.primary.select`        |                                                                                                |
| `ui.debug.breakpoint`             | Breakpoint indicator, found in the gutter                                                      |
| `ui.debug.active`                 | Indicator for the line at which debugging execution is paused at, found in the gutter          |
| `ui.gutter`                       | Gutter                                                                                         |
| `ui.gutter.selected`              | Gutter for the line the cursor is on                                                           |
| `ui.gutter.fold`                  | `▸` of a closed fold in the fold column; falls back to `ui.linenr.selected`                    |
| `ui.gutter.foldable`              | `▾` where a block starts in the fold column; falls back to `ui.linenr`                         |
| `ui.linenr`                       | Line numbers                                                                                   |
| `ui.linenr.selected`              | Line number for the line the cursor is on                                                      |
| `ui.linenr.normal`, `ui.linenr.insert`, `ui.linenr.select` | Line numbers in each mode, used instead of `ui.linenr` and `ui.linenr.selected` with [`gutters.line-numbers.same-color`](./editor.md#editorguttersline-numbers-section). Without them, `ui.linenr` |
| `ui.statusline`                   | Statusline                                                                                     |
| `ui.statusline.inactive`          | Statusline (unfocused document)                                                                |
| `ui.winbar`                       | The bar of plugins at the top of windows (`helix.winbar`); falls back to `ui.statusline`       |
| `ui.winbar.inactive`              | That bar in windows without the focus; falls back to `ui.statusline.inactive`                  |
| `ui.float`                        | A floating window of a plugin (`helix.ui.float`); falls back to `ui.popup`                     |
| `ui.float.border`                 | Its frame; falls back to `ui.window`                                                           |
| `ui.float.border.focused`         | The frame of the float that has the keys; falls back to `ui.float.border`, then `ui.text.focus`|
| `ui.statusline.normal`            | Statusline mode during normal mode ([only if `editor.color-modes` is enabled][editor-section]) |
| `ui.statusline.insert`            | Statusline mode during insert mode ([only if `editor.color-modes` is enabled][editor-section]) |
| `ui.statusline.select`            | Statusline mode during select mode ([only if `editor.color-modes` is enabled][editor-section]) |
| `ui.statusline.separator`         | Separator character in statusline                                                              |
| `ui.bufferline`                   | Style for the buffer line                                                                      |
| `ui.bufferline.active`            | Style for the active buffer in buffer line                                                     |
| `ui.bufferline.background`        | Style for bufferline background                                                                |
| `ui.tabline`                      | The tab line (shown while there are several tab pages); falls back to `ui.bufferline`         |
| `ui.tabline.active`               | The tab page shown in the tab line; falls back to `ui.bufferline.active`                       |
| `ui.tabline.background`           | The tab line's background; falls back to `ui.bufferline.background`                            |
| `ui.breadcrumb`                   | The [breadcrumb bar](./editor.md#editorbreadcrumb-section) (falls back to `ui.text`)           |
| `ui.breadcrumb.separator`         | The ` > ` separators and the `…` of the breadcrumb bar                                         |
| `ui.popup`                        | Documentation popups (e.g. Space + k), notification popups, and cmdline popup background       |
| `ui.popup.explorer`               | File tree panel background (falls back to `ui.popup`)                                           |
| `ui.popup.info`                   | Prompt for multiple key options                                                                |
| `ui.popup.title`                  | The title in the border of pickers and the command line popup. Without it, plain borders draw the title in the border's style; gradient borders in the gradient's colors, or in `ui.text` where those would be hard to read on the background (light themes) |
| `ui.popup.border`                 | Border color of pickers, previews, the explorer, popups (hover, signature help, completion documentation), notifications and the cmdline when `gradient-borders` is off. Falls back to the foreground of `ui.window`, then `ui.text`; only the foreground is used |
| `ui.explorer.border`              | The separator of a pinned explorer and the frame of the floating explorer. Falls back to `ui.virtual` for the separator and `ui.popup.border` for the frame. Ignored for the frame while `[editor.gradient-borders]` is enabled |
| `ui.explorer.tree`                | Tree guide lines (`│ ├ └`, or `├─ └─ │`) of the explorer on normal rows. Falls back to `ui.virtual` |
| `ui.explorer.tree.selected`       | Tree guide lines of the explorer on the selected row. Falls back to the normal guide style over the selection highlight |
| `ui.explorer.path`                | The path from the root of the explorer to the selected row: the root row, the ancestor rows and the selected row, with their own guide lines. Sibling rows are not highlighted. Falls back to `ui.cursorline.primary`, then to `ui.selection`, so the selected row stands out |
| `ui.explorer.marked`              | The `●` and the names of the explorer's marked entries. Falls back to `ui.text.focus` |
| `ui.explorer.clipboard`           | The `→` (to move) / `+` (to copy) in front of the entries in the explorer's clipboard. Falls back to `ui.text.inactive` |
| `ui.explorer.directory`           | Folder names (and glyphs) in the explorer. Falls back to `ui.text.directory` |
| `ui.explorer.directory.icon`      | Folder glyphs in the explorer. Falls back to `ui.explorer.directory` |
| `ui.explorer.icon`                | File icons in the explorer without a colour of their own. Falls back to the text's colour |
| `ui.explorer.ignored`             | What the ignore files hide in the explorer: name, icon and the `[icons.vcs] ignored` glyph. Falls back to `ui.text.inactive` |
| `ui.explorer.unsaved`             | Names of files with unsaved changes in the explorer, and their glyph. Falls back to `warning` |
| `ui.explorer.diagnostic.error`    | The explorer's diagnostic glyphs (also `.warning`, `.info`, `.hint`). Fall back to `error`, `warning`, `info` and `hint` |
| `ui.picker.header`                | Header row area in pickers with multiple columns                                               |
| `ui.picker.header.column`         | Column names in pickers with multiple columns                                                  |
| `ui.picker.header.column.active`  | The column name in pickers with multiple columns where the cursor is entering into.            |
| `ui.window`                       | Borderlines separating splits                                                                  |
| `ui.help`                         | Description box for commands                                                                   |
| `ui.text`                         | Default text style, command prompts, popup text, etc.                                          |
| `ui.text.focus`                   | The currently selected line in the picker                                                      |
| `ui.text.inactive`                | Same as `ui.text` but when the text is inactive (e.g. suggestions)                             |
| `ui.text.info`                    | The key: command text in `ui.popup.info` boxes                                                 |
| `ui.text.directory`               | Directory names in prompt completion                                                           |
| `ui.text.symlink`                 | Symlink names in prompt completion                                                             |
| `ui.virtual.ruler`                | Ruler columns (see the [`editor.rulers` config][editor-section])                               |
| `ui.virtual.whitespace`           | Visible whitespace characters                                                                  |
| `ui.virtual.indent-guide`         | Vertical indent width guides                                                                   |
| `ui.virtual.inlay-hint`           | Default style for inlay hints of all kinds                                                     |
| `ui.virtual.code-lens`            | Code lens labels at the end of lines (falls back to `ui.virtual.inlay-hint`)                   |
| `ui.virtual.inlay-hint.parameter` | Style for inlay hints of kind `parameter` (language servers are not required to set a kind)    |
| `ui.virtual.inlay-hint.type`      | Style for inlay hints of kind `type` (language servers are not required to set a kind)         |
| `ui.virtual.inline-value`         | Style for the variable values shown at the end of lines while debugging (falls back to `ui.virtual.inlay-hint`) |
| `ui.virtual.wrap`                 | Soft-wrap indicator (see the [`editor.soft-wrap` config][editor-section])                      |
| `ui.virtual.jump-label`           | Style for virtual jump labels                                                                  |
| `ui.virtual.inline-blame`         | Inline blame indicator (see the [`editor.inline-blame` config][editor-section])                |
| `ui.virtual.inline-completion`    | Inline completion suggestions (ghost text, see [`editor.inline-completion`](./editor.md#editorinline-completion-section)); falls back to `ui.virtual.inlay-hint` |
| `ui.virtual.fold-decoration`      | A closed [fold](./textobjects.md#on-the-screen): its `▸ N lines · function` label, and its background on the whole line it hangs from; falls back to `ui.virtual` |
| `ui.menu`                         | Code and command completion menus                                                              |
| `ui.menu.selected`                | Selected autocomplete item                                                                     |
| `ui.menu.scroll`                  | `fg` sets thumb color, `bg` sets track color of scrollbar                                      |
| `ui.scrollbar`                    | The cells of the editor's scrollbar (`[editor.scrollbar]`) without the handle or a mark; none by default |
| `ui.scrollbar.handle`             | Its handle: the background (mixed with `ui.background` by `handle.blend`) and the text's colour; falls back to the background of `ui.cursorcolumn.primary`, `ui.cursorline.primary`, then `ui.selection` |
| `ui.scrollbar.cursor`             | The cursor's mark; falls back to `ui.text`                                                     |
| `ui.scrollbar.search`             | The search matches' marks; falls back to `ui.cursor.match`, then the background of `ui.selection` |
| `ui.scrollbar.error`, `.warning`, `.info`, `.hint` | The diagnostics' marks; fall back to `error`, `warning`, `info`, `hint`   |
| `ui.scrollbar.misc`               | Plugins' marks without a type of their own; falls back to `ui.text`                            |
| `ui.scrollbar.git.add`, `.change`, `.delete` | The git changes' marks; fall back to `diff.plus`, `diff.delta`, `diff.minus`     |
| `ui.selection`                    | For selections in the editing area                                                             |
| `ui.selection.primary`            |                                                                                                |
| `ui.highlight`                    | Highlighted lines in the picker preview                                                        |
| `ui.highlight.yank`               | Text just yanked, for a moment (`yank-highlight`); falls back to `ui.highlight`, then `ui.selection`|
| `ui.highlight.frameline`          | Line at which debugging execution is paused at                                                 |
| `ui.diff.add`                     | Background of added lines in a [side-by-side diff](./diff.md) (default: `diff.plus` mixed into the background, or a green tint if it is a grey) |
| `ui.diff.delete`                  | Background of removed lines in a side-by-side diff (default: from `diff.minus`)               |
| `ui.diff.change`                  | Background of changed lines in a side-by-side diff (default: from `diff.delta`)               |
| `ui.diff.change.emphasis`         | Background of the changed words of changed lines in a side-by-side diff (default: from `diff.delta`, stronger) |
| `ui.cursorline.primary`           | The line of the primary cursor ([if cursorline is enabled][editor-section])                    |
| `ui.cursorline.secondary`         | The lines of any other cursors ([if cursorline is enabled][editor-section])                    |
| `ui.cursorcolumn.primary`         | The column of the primary cursor ([if cursorcolumn is enabled][editor-section])                |
| `ui.cursorcolumn.secondary`       | The columns of any other cursors ([if cursorcolumn is enabled][editor-section])                |
| `warning`                         | Diagnostics warning (gutter), warning notification text                                        |
| `warning.diagnostic.inline`       | The inline diagnostic for the warning severity                                                 |
| `error`                           | Diagnostics error (gutter), error notification text                                            |
| `error.diagnostic.inline`         | The inline diagnostic for the error severity                                                   |
| `info`                            | Diagnostics info (gutter), info notification text                                              |
| `info.diagnostic.inline`          | The inline diagnostic for the info severity                                                    |
| `hint`                            | Diagnostics hint (gutter), hint notification text                                              |
| `hint.diagnostic.inline`          | The inline diagnostic for the hint severity                                                    |
| `diagnostic`                      | Diagnostics fallback style (editing area)                                                      |
| `diagnostic.hint`                 | Diagnostics hint (editing area)                                                                |
| `diagnostic.info`                 | Diagnostics info (editing area)                                                                |
| `diagnostic.warning`              | Diagnostics warning (editing area)                                                             |
| `diagnostic.error`                | Diagnostics error (editing area)                                                               |
| `diagnostic.unnecessary`          | Diagnostics with unnecessary tag (editing area)                                                |
| `diagnostic.deprecated`           | Diagnostics with deprecated tag (editing area)                                                 |
| `tabstop`                         | Snippet placeholder                                                                            |

### Comment annotations

Task tags in comments — `TODO:`, `FIXME:`, `HACK:`, `NOTE:`, `UNDONE:`, … — are
highlighted with one scope per keyword. Each scope consists of the keyword's
severity class and the keyword itself, e.g. `info.todo` or `error.fixme`.
Scoped keys that a theme does not define fall back to the keyword's severity
key, so a theme still colors every tag through `error`, `warning`, `info` and
`hint` without knowing them.

| Scopes              | Falls back to | Tags |
| ---                 | ---           | ---  |
| `error.<keyword>`   | `error`       | `bug`, `fixme`, `issue`, `xxx`, `fix` (`FIXIT`), `safety`, `fail` (`FAILED`), `debug`, `invariant`, `compliance`, `panic`, `security`, `broken` |
| `warning.<keyword>` | `warning`     | `hack` (`WORKAROUND`), `warn` (`WARNING`), `test`, `temp`, `untested` |
| `info.<keyword>`    | `info`        | `info`, `note` (`NOTES`), `todo` (`TO-DO`), `undone`, `perf` (`PERFORMANCE`), `optimize` (`OPTIMISE`), `question` (`ASK`), `review` (`PR`, `CR`), `refactor` |
| `hint.<keyword>`    | `hint`        | `hint`, `mark` (`MARKER`, `BOOKMARK`), `passed`, `stub` (`MOCK`), `tip`, `done` |

47 tags share 33 keys, with the aliases listed in parens. Tags are written in
capitals, usually followed by a colon, and may name a user, as in
`TODO(user):`; a bare keyword without the colon (`// TODO later`) is
highlighted too, except for the hyphenated `TO-DO`. The task-tag pickers
(`Space t`, `Space T`) list every tag written with the colon, but written bare
only `TODO`, `FIXME`, `FIXIT`, `XXX`, `HACK` and `BUG`: the other keywords
are often ordinary words in prose (`PR`, `TEST`, `DEBUG`, `INFO`, …). Surrounding
comment text keeps the regular `comment` style, so only the tag itself is
accentuated. Tags are recognized in every language whose comments inject the
`comment` grammar — all mainstream languages do; languages without the
injection simply keep plain comment styling:

```rust
// TODO: move this to a shared module
// FIXME(user): breaks on empty files, see #1292
// HACK: unparsable without the preprocessor
// BUG: release-blocker, file a follow-up
```

Style individual keywords by overriding their scopes:

```toml
# In ~/.config/helix/themes/my-theme.toml
inherits = "default"

"info.todo" = { fg = "yellow", modifiers = ["bold"] }    # TODO, TO-DO
"error.fixme" = { fg = "red", modifiers = ["bold"] }     # FIXME
"warning.hack" = { fg = "purple", modifiers = ["bold"] } # HACK, WORKAROUND
"info.note" = { fg = "green" }                           # NOTE, NOTES
```

To change all tags of a severity at once, define the severity key they fall
back to (e.g. `"info"` above).

### Notification and Cmdline Popup Styling

When using noice-style notifications (`editor.notifications.style = "popup"`) or the cmdline popup (`editor.cmdline.style = "popup"`), the following theme keys control their appearance:

| Key | Description |
| --- | ----------- |
| `ui.popup` | Background color for notification and cmdline popups |
| `ui.popup.border` | Border color for popups |
| `error`, `warning`, `info`, `hint` | The header of a notification of that severity (its icon, its title, the time and the line under them); without a header, its text |
| `ui.text.focus` | Command icon styling in cmdline popup |

A notification has a header: the icon and the severity (`⚠ Warning`) on the left, the time
on the right, a line under them, and the message below. Each part has a scope of its own,
and falls back to the ones above. The scopes with `<severity>` (`error`, `warning`, `info`
or `hint`) are for the notifications of that severity, and the same scope without it for
all of them:

| Key | Description | Falls back to |
| --- | ----------- | ------------- |
| `ui.notification` | The background of a notification | `ui.popup` |
| `ui.notification.text` | The message | the text color of `ui.popup`, or the severity's scope without a header |
| `ui.notification.<severity>` | The icon and the title in the header | the severity's scope (`warning`) |
| `ui.notification.time`, `ui.notification.time.<severity>` | The time in the header | the title's |
| `ui.notification.separator`, `ui.notification.separator.<severity>` | The line under the header | the title's |
| `ui.notification.border`, `ui.notification.border.<severity>` | The border (not a gradient one) | `ui.popup.border` |

For example, a dark card with the header in the severity's color, a dimmer line, the time in
gray, and an error with a red border:

```toml
# In ~/.config/helix/themes/my-theme.toml
inherits = "your-base-theme"

"ui.notification" = { bg = "#0b0b0b" }
"ui.notification.text" = { fg = "#cdd6f4" }
"ui.notification.warning" = { fg = "#e0b060" }
"ui.notification.error" = { fg = "#f38ba8", modifiers = ["bold"] }
"ui.notification.info" = { fg = "#89b4fa" }
"ui.notification.time" = { fg = "#7f849c" }
"ui.notification.separator.warning" = { fg = "#7a6030" }
"ui.notification.border" = { fg = "#313244" }
"ui.notification.border.error" = { fg = "#f38ba8" }
```

If your theme has poor contrast for notifications, the base scopes do for all popups:

```toml
"ui.popup" = { bg = "#1a1a1a", fg = "#ffffff" }
"ui.popup.border" = { fg = "#888888" }
"error" = { fg = "#ff5555" }
"warning" = { fg = "#ffaa00" }
"info" = { fg = "#55aaff" }
"hint" = { fg = "#888888" }
```

[editor-section]: ./editor.md#editor-section
[#2380]: https://github.com/helix-editor/helix/issues/2380

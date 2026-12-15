# Plugins

This fork can run plugins written in Lua 5.4. A plugin reacts to editor events, registers
`:` commands, reads and edits buffers, draws annotations, and opens prompts, menus and
pickers.

- [Where plugins live](#where-plugins-live)
- [Configuration](#configuration)
- [Permissions](#permissions)
- [Running plugin code](#running-plugin-code)
- [Sandbox](#sandbox)
- [Events](#events)
- [API reference](#api-reference)

## Where plugins live

Each plugin is a directory inside a plugin directory. By default these are searched:

- `plugins/` in the Helix config directory (`~/.config/helix/plugins/` on Linux and macOS,
  `%AppData%\helix\plugins\` on Windows)
- `/usr/share/helix/plugins/` and `/usr/local/share/helix/plugins/` (Linux)
- `/Library/Application Support/helix/plugins/` (macOS)

```
~/.config/helix/plugins/
└── my-plugin/
    ├── plugin.toml    # metadata (optional)
    ├── init.lua       # entry point (required, unless plugin.toml names another one)
    └── util.lua       # loaded with require("my-plugin.util")
```

`plugin.toml` is optional; without it the plugin is named after its directory. All its fields
but `name` and `version` are optional:

```toml
name = "my-plugin"
version = "0.1.0"
description = "My first Helix plugin"
author = "Your Name"
entry = "init.lua"
permissions = ["read", "ui", "commands"]   # what it needs, see Permissions
```

A minimal `init.lua` (registering a command needs the `commands` permission, granted in
`config.toml`; see [Permissions](#permissions)):

```lua
helix.on("buffer_open", function(event)
    helix.log.info("opened " .. tostring(event.path))
end)

helix.register_command({
    name = "hello",
    doc = "Say hello",
    handler = function(args)
        helix.ui.notify("Hello " .. (args[1] or "world"))
    end,
})
```

Run `:hello` (or bind it to a key like any typable command; it is also listed in the command
palette). `:reload-all-plugins` loads every plugin again without restarting Helix: handlers,
commands and pending callbacks of the old ones are dropped first.

The repository has four examples in `contrib/plugins/`: an `auto-save` skeleton,
`inline-diagnostic`, which shows the diagnostics of the cursor line in a panel (`set_panel`),
`hlslens`, a port of [nvim-hlslens](https://github.com/kevinhwang91/nvim-hlslens), and
`plaintasks`, task lists like Sublime Text's [PlainTasks](https://github.com/aziz/PlainTasks)
(see [Search lenses](#search-lenses-hlslens),
[Inline diagnostics](#inline-diagnostics-inline-diagnostic) and
[Task lists](#task-lists-plaintasks)). Copy a directory to `~/.config/helix/plugins/` and
name it in a `[[plugins.plugins]]` entry (below) to use it.

## Configuration

Plugins are set up in the `[plugins]` section of the **global** `config.toml`:

```toml
[plugins]
enabled = true                          # false: no plugin is loaded
plugin_dirs = ["~/src/helix-plugins"]   # replaces the default directories

[[plugins.plugins]]
name = "greeter"                        # the plugin's name (plugin.toml or directory)
enabled = true
config = { greeting = "hi", nested = { level = 2 } }
permissions = ["commands"]              # beyond "read" and "ui", see Permissions

[[plugins.plugins]]
name = "auto-save"
enabled = false                         # skip this one
```

| Key | Description | Default |
| --- | --- | --- |
| `enabled` | Load plugins at all | `true` |
| `plugin_dirs` | Directories to search for plugins. When set, the default directories are not searched. A leading `~` is expanded to the home directory, and a relative path is relative to the Helix config directory (`plugins` is `~/.config/helix/plugins` on Linux) | the default directories |
| `plugins` | One `[[plugins.plugins]]` entry per plugin to configure: `name`, `enabled` (default `true`), `config`, a table the plugin reads with `helix.get_config()`, and `permissions`, what it may do beyond the defaults (see [Permissions](#permissions)) | `[]` |

The plugins of a directory are loaded in the order of their folders' names.

Only the plugins with an entry are loaded: a plugin directory found in `plugin_dirs` without
one runs nothing, and a line in the log (`:log-open`) says it was not loaded, with its path.
An entry with the name alone loads the plugin with the default permissions (`read` and `ui`):

```toml
[[plugins.plugins]]
name = "inline-diagnostic"
```

The keys are written with underscores (`plugin_dirs`),
unlike the `[editor]` keys.

- The section is read from the global config file only. A workspace's `.helix/config.toml`
  cannot enable plugins or point Helix at other plugin directories: a `[plugins]` section
  there is ignored, with a warning in the log.
- An invalid `[plugins]` section (`enabled = 3`, say) is a config error, like any other.
- `:config-reload` reads the section again: when a plugin's entry (its `config`,
  `permissions`, `enabled`) or `plugin_dirs` changed, the plugins are loaded again with the
  new settings, like `:reload-all-plugins` does (their timers, drawings and bindings start
  over). Switching plugins on or off as a whole (`enabled` of `[plugins]`) takes a restart.
  `:reload-all-plugins` loads the plugins' code again with the settings in effect.

## Permissions

A plugin loads only when it has a `[[plugins.plugins]]` entry in `config.toml` (see
[Configuration](#configuration)). It may then look at the editor and show things; anything
else is granted per plugin, in that entry:

```toml
[[plugins.plugins]]
name = "formatter-on-save"
permissions = ["edit", "files"]
```

| Permission | Allows | Default |
| --- | --- | --- |
| `read` | Reading buffers, windows, selections, diagnostics, registers and settings; `helix.on` (hearing of events) | granted |
| `ui` | Messages, prompts, pickers, menus, annotations, panels, the theme | granted |
| `edit` | Changing buffers: text, selections, cursor, mode, registers, undo/redo | |
| `windows` | Opening files and windows, splitting, focusing, closing, quitting | |
| `files` | Writing buffers to disk (`helix.editor.save`, `:write`, `:move`...) | |
| `commands` | Registering `:` commands, and running Helix's own with `helix.editor.execute_command` | |
| `config` | Changing settings: `:set`, `:toggle`, `:config-reload`, `:lang`, `:cd`, `:lsp-restart`... | |
| `keymaps` | Changing key bindings | |
| `explorer` | Controlling the file explorer, and adding keys to it (`helix.explorer.add_action`) | |
| `diff` | The side-by-side diffs: reading them, marking their changes, adding keys to them, opening and closing them (`helix.diff`) | |
| `quickfix` | Adding keys and marks to the quickfix panel (`helix.quickfix.add_action`, `decorate`) | |
| `shell` | Running programs: `helix.process`, `:sh`, `:pipe`, `:insert-output`, debug adapters, `:lsp-workspace-command`, `:workspace-trust`, the settings that run programs (`:set shell`, `clipboard-provider`), and the language server requests that are not only reads (`workspace/executeCommand`, a server's own methods, notifications) | |

`"all"` grants everything. An unknown name is a config error.

- **What a plugin asks for**: a plugin can list the permissions it needs in its `plugin.toml`
  (`permissions = ["read", "ui", "edit"]`). It then gets no more than that, whatever is
  granted; what it asks for and is not granted is reported in the status line (and the log)
  when it loads. Without the list it gets the defaults and its grants. A plugin may also
  leave out a default (`["read"]`: no messages).
- **Refused calls** raise an error that names the permission and how to grant it:
  `plugin 'x' may not use helix.editor.save: it needs the 'files' permission (grant with
  permissions = ["files"] ...)`. `helix.permissions()` lists what the calling plugin may do,
  `helix.has_permission("edit")` checks one.
- **Commands run by plugins**: `helix.editor.execute_command` needs `commands` and what the
  command itself needs: `:write` needs `files` too, `:vsplit` `windows`, `:sh` `shell`.
  `helix.editor.save()`/`save_all()` need only `files`, `quit()` only `windows`.
- **Isolation**: every plugin has a Lua state of its own. A plugin cannot change what another
  calls (its `helix` table, `string` functions, globals), act with another's permissions, nor
  take over another plugin's `:` command. Plugins that want to share code `require` the same
  module, each loading its own copy.

## Running plugin code

Plugin code runs on the editor's thread: while it runs, the editor does not draw or read
keys. Keep handlers short, especially for frequent events (`key_press`, `selection_change`,
`buffer_changed`). What takes time runs in the background with a callback: timers
(`helix.defer`, `helix.every`), programs (`helix.process`) and language server requests
(`helix.lsp.request`); the callbacks run on the editor's thread, with the time limit, when
the result is in.

- **Time limit**: loading a plugin, and each call of an event handler, a command or a UI
  callback, may run for at most 2 seconds. Then it is aborted with the error
  `plugin code exceeded the execution time limit`. The error cannot be caught: `pcall`,
  `xpcall`, `coroutine.resume`, `coroutine.close` and `load` raise it again, and the string
  pattern functions (`find`, `match`, `gmatch`, `gsub`) check the limit too. An event
  handler that runs out of time 3 times in a row is switched off, with a message in the
  status line (it would hold the editor for 2 seconds on every event);
  `:reload-all-plugins` turns it on again.
- **Memory limit**: the Lua state may use at most 512 MiB; beyond that, allocations fail
  with a `not enough memory` error.
- **Errors** of a handler are written to the log (`:log-open`) and do not stop the
  handlers of other plugins.
- **Output**: `print` and `warn` write to the Helix log, not to the terminal.

## Sandbox

- `io`, `os.execute`, `os.exit`, `os.remove`, `os.rename`, `os.tmpname`, `os.setlocale`,
  `loadfile`, `dofile` and the `debug` library are not available. `load` only accepts source
  text, not precompiled chunks.
- `require` loads Lua modules from the plugin directories only (`require("my-plugin.util")`
  loads `<plugin dir>/my-plugin/util.lua`), never from the working directory; C modules
  cannot be loaded.
- `setmetatable` refuses metatables with a `__gc` field: finalizers would run outside the
  time limit.
- Each plugin has a Lua state of its own and may only do what it is granted (see
  [Permissions](#permissions)). Still, `os.getenv` and `os.time`/`clock`/`date` are
  available, and a plugin granted `shell` can run any program: grant it only to plugins you
  trust.

## Events

`helix.on(event, function(event) ... end)` registers a handler; an unknown event name is an
error. The `event` table has a `type` field (the event name) and, depending on the event:

| Event | Fields | Emitted |
| --- | --- | --- |
| `init` | | after all plugins are loaded (also after `:reload-all-plugins`) |
| `ready` | | once at startup, after `buffer_open` of the files given on the command line |
| `exit` | | when Helix exits, before the last writes: buffers saved now are written |
| `buffer_open` | `document_id`, `path` | when a file is opened |
| `buffer_changed` | `document_id`, `path`, `changes` | when a buffer's text changes; at most once per buffer per frame, however many edits were made (previews, such as a completion being shown, do not count). `changes` lists what changed since the last `buffer_changed` of the buffer, see [Changes](#changes) |
| `buffer_pre_save` | `document_id`, `path` | before a buffer is written: edits the handler makes are part of the saved file; returning `false` cancels the save (a [hook](#hooks)) |
| `buffer_post_save` | `document_id`, `path` | after a buffer was written |
| `buffer_save_failed` | `document_id`, `path`, `error` | when writing a buffer failed |
| `buffer_close` | `document_id`, `path` | when a buffer is closed |
| `buffer_rename` | `document_id`, `path`, `old_path` | when a buffer's path changes (`:write <path>`, `:move`) |
| `buffer_focus_lost` | `document_id`, `path` | when the focus leaves a buffer (another window, another buffer in the window) |
| `language_change` | `document_id`, `language`, `old_language` | when a buffer's language changes (`:lang`, a rename); `nil` for none |
| `selection_change` | `document_id`, `path` | when the selection or cursor moves; at most once per buffer per frame |
| `mode_change` | `old_mode`, `new_mode` (`"normal"`, `"insert"`, `"select"`) | on mode switches |
| `key_press` | `key` (e.g. `"a"`, `"C-s"`, `"ret"`) | for every key |
| `key_pre` | `key`, `mode` (`"normal"`, `"insert"`, `"select"`) | before a key is handled (in the editor, a picker, a prompt...): returning `false` drops it (a [hook](#hooks)) |
| `insert_char` | `char`, `document_id` | for every character typed in insert mode |
| `command` | `name` (`"move_char_left"`, `"write"`, ...) | after each command run from a key, `:` or a macro |
| `command_pre` | `name`, `args` (the arguments as typed, `""` for none) | before a command runs from a key, a macro or the command line: returning `false` keeps it from running (a [hook](#hooks)) |
| `scroll` | `window_id`, `document_id`, `top_char` | when a window scrolls (once per frame) |
| `window_open` | `window_id`, `document_id` | when a window opens (`:vsplit`, ...) |
| `window_close` | `window_id`, `document_id` | when a window closes |
| `window_focus` | `window_id`, `document_id`, `previous_window_id` | when another window gets the focus |
| `view_change` | | when the terminal is resized |
| `focus_gained`, `focus_lost` | | when the terminal gets or loses the focus (terminals with focus reporting) |
| `paste` | `text` | when text is pasted into the terminal (bracketed paste) |
| `mouse` | `kind` (`"down"`, `"up"`, `"drag"`, `"scroll_up"`, `"scroll_down"`, `"scroll_left"`, `"scroll_right"`), `button` (`"left"`, `"right"`, `"middle"` or `nil`), `row`, `col`, `modifiers` (`"C-S"`, `""`) | for clicks, drags and the wheel (not plain moves) |
| `idle` | | after [`idle-timeout`](./editor.md#editor-section) without input, like Vim's `CursorHold`; runs right away |
| `config_change` | | when the settings change (`:set`, `:config-reload`); once per frame |
| `theme_change` | `theme`, `old_theme` | when the theme changes |
| `cwd_change` | `path`, `old_path` | when the working directory changes (`:cd`) |
| `lsp_initialized` | `language_server_id`, `name` | when a language server has finished initializing |
| `lsp_attach` | `document_id`, `language_server_id`, `name` | when a language server is attached to a buffer, once per server and buffer |
| `lsp_detach` | `document_id`, `language_server_id`, `name` | when a language server stops serving a buffer that stays open |
| `lsp_exit` | `language_server_id`, `name` | when a language server exits |
| `lsp_diagnostic` | `document_id`, `path` | when a buffer's diagnostics change |
| `explorer_select` | `path` | when the cursor of the file explorer moves to another path |
| `file_create` | `path`, `is_dir` | when the file explorer created a file or folder |
| `file_rename` | `path`, `old_path` | when the file explorer renamed or moved (cut and paste) a file or folder |
| `file_copy` | `path`, `source` | when the file explorer copied a file or folder |
| `file_delete` | `path`, `is_dir` | when the file explorer deleted a file or folder |
| `explorer_open` | `path`, `how` (`"replace"`, `"vsplit"`, `"hsplit"`) | when a file is opened from the file explorer |
| `diff_open` | `left_window_id`, `right_window_id`, `left_document_id`, `right_document_id` | when a side-by-side diff opens |
| `diff_update` | the same | when the changes of a diff are worked out again (an edit, a save, staging) |
| `diff_close` | the same | when a diff closes |
| `prompt_open` | `prompt`, `kind`, `text`, `register` | when a prompt opens: the command line, a search, select, a plugin's prompt... (not a picker's filter). `prompt` is its label, `kind` one of `search` (both directions), `command`, `select`, `split`, `keep`, `remove`, `replace`, `shell` or `other`, `register` its history register, if any. The prompt reports itself as it is first drawn; what the handlers change is drawn right after, in a frame of its own, without waiting for a key |
| `prompt_change` | `prompt`, `kind`, `text`, `register` | when its text changes: a key typed or deleted, a paste, a history entry, a completion |
| `prompt_close` | `prompt`, `kind`, `text`, `register`, `accepted` | when it closes: `accepted` is `true` for Enter (`text` is then what runs, the last entry for an empty search), `false` for Esc or when something else closed it |

`path` is `nil` for a buffer without a file. `document_id` is the same string `buffer:id()`
returns (`helix.buffer.get_by_id(id)` turns it into a buffer), and `window_id` the one
`window:id()` returns. `language_server_id` is a number.

Helix does not queue an event no plugin has a handler for. Except for `ready`, `init`,
`exit`, `idle`, `view_change`, `buffer_save_failed`, `buffer_post_save` and
`buffer_pre_save`, events are queued while the editor works and handed to the handlers before
the next frame (a frame queues at most 10 000; a long macro does not turn into as many
handler calls). `buffer_pre_save` runs right before the write; when the save comes from
plugin code that is running (a command calling `helix.editor.save()`), the handlers hear of
it with the next frame instead, and their edits are not part of that write.

### Hooks

`buffer_pre_save`, `key_pre` and `command_pre` are hooks: their handlers run right away, in
the order they were added, and one returning `false` stops what the event is about (the
save fails with "the save was cancelled by a plugin", the key is dropped, the command does
not run); the handlers after it are not called. Any other value, `nil` included, lets it go
on; a handler that fails is logged and skipped. Hooks do not run for what running plugin
code does itself (`helix.editor.run`, `helix.editor.save()`): a plugin is not interrupted by
the hooks. Keep them quick: `key_pre` runs before every key.

```lua
-- no `:write` of a file under `generated/`, and no `x` in normal mode
helix.on("command_pre", function(event)
    assert(type(event.name) == "string" and type(event.args) == "string")
    local buffer = helix.buffer.get_current()
    local path = buffer:get_path() or ""
    if (event.name == "write" or event.name == "w") and path:find("/generated/", 1, true) then
        helix.ui.notify("generated files are not edited by hand")
        return false
    end
end)
helix.on("key_pre", function(event)
    assert(type(event.key) == "string" and type(event.mode) == "string")
    if event.key == "x" and event.mode == "normal" then
        return false
    end
end)
```

### Events of plugins

Plugins send each other events of their own: `helix.emit(name, data)` (`read`), with a
name `"namespace:name"` (the plugin's name as the namespace, say), and `helix.on(name, fn)`
in any plugin to hear them. `data` is `nil`, a boolean, a number, a string or a table of
them (copied: plugins share no Lua value). The handlers run with the next frame (an event
emitted by one of them in the round after), with `{ type = name, from = <the emitting
plugin>, data = data }`. At most 10 000 events wait; `emit` is an error past that.

```lua
-- in the plugin "git": tell the others when the branch changes
helix.emit("git:branch", { name = "main", ahead = 2 })

-- in another plugin
helix.on("git:branch", function(event)
    assert(event.from == "git" and type(event.data.name) == "string")
    assert(math.type(event.data.ahead) == "integer")
    helix.statusline.set("branch", { text = event.data.name })
end)
```

## API reference

Positions: buffer **lines are 1-based** in `get_line`, `insert` and `delete`; char indices,
rows and columns elsewhere are **0-based**. Columns past the end of a line are clamped to the
end of that line (before its line ending), lines past the end to the last line.

Functions that need the editor raise an error when called outside of plugin code run by the
editor; the `helix.ui` messages, `helix.editor.mode`/`*_mode` and the `helix.editor`
functions that run commands then do nothing instead.

Each function needs a [permission](#permissions): the `helix.buffer` and `helix.window`
getters, `helix.lsp`, `helix.on` and the `helix.editor` getters need `read`; `helix.ui`,
`set_status`, `set_annotations`, `set_overlays`, `set_line_number_styles`,
`set_scrollbar_marks` and `set_panel`
need `ui`; changes of buffers (`insert`,
`delete`, selections, cursor, modes, registers, undo/redo) need `edit`; `open`, `close`,
`quit` and `window:focus()` need `windows`; `save` and `save_all` need `files`;
`register_command` needs `commands`, and `execute_command` needs `commands` and what the
command needs. `helix.log`, `helix.get_config()`, `helix.permissions()` and
`helix.has_permission()` need none.

### Commands and configuration

- `helix.register_command{ name = ..., doc = ..., args = ..., handler = function(args) end }`
  registers a typable command: `:` completes it, and shows `doc` (or `description`) and
  `args` below the command line while it is typed; the command palette (`<space>?`) lists it,
  with the keys bound to it (bind them to `":name"` rather than to a function for that).
  `handler` gets the arguments as a table of strings. Built-in commands of the same name take
  precedence.
- `helix.get_config()`: the `config` table of the calling plugin's `[[plugins.plugins]]`
  entry (nested tables included), or `nil` when it has none.
- `helix.version`: the Helix version string.
- `helix.permissions()`: the permissions of the calling plugin, `{ "read", "ui", ... }`;
  `helix.has_permission(name)`: whether it has that one (an unknown name is an error).
- A command name belongs to the plugin that registered it first: another plugin cannot
  register it again.

### `helix.buffer`

- `get_current()`: the buffer of the focused window.
- `get_by_id(id)`: the buffer with that id, or `nil`.
- `list()`: all open buffers.
- `create(text, language)`: a new scratch buffer holding `text` (both optional), loaded but
  not shown: show it with `window:set_buffer` or `helix.window.split` (`edit`).
- `annotation{ ... }`: an annotation (see `set_annotations`); a plain table works too.

Buffer methods (they raise an error once the buffer is closed):

- `get_text()`, `len()` (in chars), `line_count()`, `get_line(n)` (with its line ending),
  `get_path()` (or `nil`), `id()`, `is_modified()`, `get_language()` (or `nil`).
- `char_to_line(char_idx)`, `line_to_char(line)`, `get_visual_column(char_idx)` (0-based;
  tabs expanded, wide characters counted twice).
- `get_cursor()`: char index of the primary cursor (focused buffer only).
- `get_selections()`: `{ {anchor = ..., head = ...}, ... }` (char indices; empty unless the
  buffer is focused).
- `get_diagnostics()`: diagnostics with `range.start`, `range["end"]`, `line` (0-based),
  `message` and `severity` (`"error"`, `"warning"`, `"info"`, `"hint"` or `nil`).
- `insert(line, col, text)`, `delete(start_line, start_col, end_line, end_col)`,
  `replace(start_line, start_col, end_line, end_col, text)`, `set_text(text)`: change any
  open buffer, shown or not (a reversed range is accepted; a change of a buffer that is not
  focused is an undo step of its own) (`edit`).
- `get_lines(first, last)`: the lines `first` to `last` (1-based, inclusive; `last`
  defaults to the last line, not counting the empty one after a final line ending), without
  line endings; `get_range(start_line, start_col, end_line, end_col)`: the text between.
- `get_indents(first, last)`: the width of the indentation of the lines `first` to `last`
  (like `get_lines`) in columns, tabs expanded to the tab width; `false` for a blank line (empty,
  or only spaces and tabs). Worked out by the editor, much faster than reading the lines and
  measuring them in Lua: for what reads every line on the screen on each redraw (an indent
  guide, a block's line).

  ```lua
  local buffer = helix.buffer.create("fn main() {\n\tlet a = 1;\n\n    if a {}\n}\n")
  local indents = buffer:get_indents(1)
  assert(#indents == 5 and indents[1] == 0 and math.type(indents[1]) == "integer")
  assert(indents[2] == buffer:get_info().tab_width and indents[3] == false and indents[4] == 4)
  ```
- `set_diagnostics(list)`: diagnostics of the plugin for this buffer, shown like a language
  server's: underlined in the text, in the gutter, as inline diagnostics, in the diagnostics
  pickers (`Space d`, `Space D`) and the status line's counts, and stepped through with `]d`.
  Each is `{ message, severity, source, code }` and where it is: `line` (1-based: the line
  from its first non-blank character), `start_line`, `start_col`, `end_line`, `end_col`
  (positions like `delete`) or `from`, `to` (char indices). `severity` is `"error"`,
  `"warning"` (default), `"info"` or `"hint"`; `source` defaults to the plugin's name; `code` is
  a number or a string. Replaces the plugin's diagnostics of the buffer (those of other plugins
  and of language servers stay); returns how many were set. `clear_diagnostics()` removes them.
  They move with the text as it is edited, and go when the plugins are reloaded (`ui`). A
  linter that is not a language server can be a plugin:

  ```lua
  -- a plugin that flags lines longer than 100 characters
  helix.on("buffer_post_save", function(event)
      local buffer = helix.buffer.get_by_id(event.document_id)
      local found = {}
      for n, line in ipairs(buffer:get_lines(1)) do
          if #line > 100 then
              table.insert(found, { line = n, message = "line longer than 100", severity = "hint" })
          end
      end
      local count = buffer:set_diagnostics(found)
      assert(math.type(count) == "integer" and count == #found)
  end)
  ```
- `set_signs(list)`: gutter signs of the plugin for this buffer, `{ { line, text, ... } }`
  (`line` 1-based, `text` one cell wide, and a [style](#styles)); drawn in the diagnostics
  column (the `diagnostics` gutter) on lines without a diagnostic. Replaces the plugin's
  signs of the buffer; `set_signs({})` clears them (`ui`).
- `set_gutter(id, column)`: a gutter column of the plugin for this buffer, drawn in every
  window showing it: `{ width, position, priority, cells = { { line, text, ... } } }`.
  `width` is 1 to 20 cells (default 1); `position` `"left"` (default: before the configured
  [gutters](./editor.md#editorgutters-section)) or `"right"` (after them, next to the
  text); columns of a side are ordered by `priority` (lower first). Each cell has a `line`
  (1-based), a `text` (cut to the width) and a [style](#styles); the cells move with their
  lines as the buffer is edited. Set again with the same `id` to change it, `nil` to remove
  it (`ui`). Blame annotations, coverage marks, test results:

  ```lua
  local buffer = helix.buffer.get_current()
  buffer:set_gutter("coverage", {
      width = 2,
      cells = { { line = 1, text = "✔", fg = "green" }, { line = 2, text = "✘", style = "error" } },
  })
  local columns = buffer:get_gutters()
  assert(type(columns) == "table" and columns[1].id == "coverage")
  assert(math.type(columns[1].width) == "integer" and columns[1].width == 2)
  assert(columns[1].cells[2].line == 2 and columns[1].cells[2].text == "✘")
  buffer:set_gutter("coverage", nil)
  assert(#buffer:get_gutters() == 0)
  ```
- `get_gutters()`: the gutter columns of all plugins on this buffer: `{ { plugin, id,
  width, position, priority, cells = { { line, text } } } }` (`read`).
- `set_highlights(list)`: ranges the plugin highlights with a theme key: `{ { start_line,
  start_col, end_line, end_col, style } }` (positions like `delete`; without columns, whole
  lines) or `{ { from, to, style } }` (char indices); `style` is a theme key (`"warning"`,
  `"diff.plus"`, or one set with `helix.ui.set_style`). Replaces the plugin's highlights of
  the buffer; `set_highlights({})` clears them (`ui`).
- `set_overlays(list)` (focused buffer only): text the plugin draws over the blank cells of
  lines in the focused window: their indentation, and after their end. The text of a line is
  never covered: a cell of an overlay that would cover it is left out. Each overlay is `{ line,
  col, text, ... }`: `line` (1-based), `col` the column of its first cell (0-based, counted
  like the cursor's, tabs expanded; default 0), `text`, `rows`, and a [style](#styles).
  `rows` is which rows of a soft-wrapped line it is drawn on: `"first"` (the default; the
  only row of a line that is not wrapped), `"wrapped"` (the rows it is wrapped onto) or
  `"all"`; a wrapped row's blank cells are the indentation it keeps (none when the line is
  indented more than [`soft-wrap.max-indent-retain`](./editor.md#editorsoft-wrap-section)).
  It is drawn after the indentation guides (over them).
  Replaces the plugin's overlays of the window; `set_overlays({})` clears them. Scope lines,
  indentation guides of a plugin's own, markers in the margin of the code (`ui`):

  ```lua
  local buffer = helix.buffer.get_current()
  buffer:set_text("if ready {\n    run()\n}\n") -- needs `edit`
  buffer:set_overlays({
      { line = 2, col = 0, text = "│", fg = "#806d9c" },
      -- the `>` would cover the `r` of `run`: left out
      { line = 2, col = 2, text = "─>", style = "comment" },
  })
  local overlays = buffer:get_overlays()
  assert(type(overlays) == "table" and #overlays == 2)
  assert(math.type(overlays[1].col) == "integer" and overlays[1].col == 0)
  assert(overlays[2].line == 2 and overlays[2].text == "─>")
  buffer:set_overlays({})
  assert(#buffer:get_overlays() == 0)
  ```
- `get_overlays()` (focused buffer only): the overlays of all plugins in the focused window,
  `{ { plugin, line, col, text, rows } }` (`read`); `clear_overlays()`: removes the calling
  plugin's overlays of this buffer in every window (`ui`).
- `set_line_number_styles(list)` (focused buffer only): styles of the line numbers of lines
  in the focused window, over the theme's (`ui.linenr`, `ui.linenr.selected`): `{ { line,
  ... } }` or `{ { start_line, end_line, ... } }` (1-based, both included) with a
  [style](#styles). Replaces the plugin's styles of the window; `{}` clears them. The lines
  of the block of code being worked on, of a search's matches, of a test that failed (`ui`):

  ```lua
  local buffer = helix.buffer.get_current()
  buffer:set_text("fn main() {\n    run();\n}\n") -- needs `edit`
  buffer:set_line_number_styles({ { start_line = 1, end_line = 3, fg = "#806d9c" } })
  local styles = buffer:get_line_number_styles()
  assert(type(styles) == "table" and #styles == 1)
  assert(math.type(styles[1].end_line) == "integer" and styles[1].end_line == 3)
  assert(styles[1].start_line == 1)
  buffer:clear_line_number_styles()
  assert(#buffer:get_line_number_styles() == 0)
  ```
- `get_line_number_styles()` (focused buffer only): the line number styles of all plugins in
  the focused window, `{ { plugin, start_line, end_line } }` (`read`);
  `clear_line_number_styles()`: removes the calling plugin's of this buffer in every window
  (`ui`).
- `set_scrollbar_marks(list)`: marks on the [scrollbar](./editor.md#editorscrollbar-section)
  (`[editor.scrollbar]`), as nvim-scrollbar's custom handlers give them: `{ { line, type,
  text, level, ... } }`. `line` is 1-based; `type` is one of `cursor`, `search`, `error`,
  `warn`, `info`, `hint`, `misc` (the default), `git-add`, `git-change` and `git-delete`: the
  mark takes its text, priority and colour; `text` replaces the type's text (one cell), `level`
  picks another of its texts (1 the first), and a [style](#styles) colours it. Replaces the
  plugin's marks of the buffer; `{}` clears them. TODO comments, bookmarks, the lines a test
  failed on (`ui`):

  ```lua
  local buffer = helix.buffer.create("one\ntwo\nthree\n")
  buffer:set_scrollbar_marks({
      { line = 2, type = "warn" },
      { line = 3, text = "T", fg = "#ffc900" },
  })
  local marks = buffer:get_scrollbar_marks()
  assert(#marks == 2 and marks[1].line == 2 and math.type(marks[1].line) == "integer")
  assert(marks[1].type == "warn" and marks[1].level == 1 and marks[1].text == nil)
  assert(marks[2].type == "misc" and marks[2].text == "T" and type(marks[2].text) == "string")
  buffer:clear_scrollbar_marks()
  assert(#buffer:get_scrollbar_marks() == 0)
  ```
- `get_scrollbar_marks()`: the scrollbar marks of all plugins in the buffer,
  `{ { plugin, line, type, level, text } }` (`read`); `clear_scrollbar_marks()`: removes the
  calling plugin's (`ui`).
- Signs, highlights, annotations, panels, overlays, line number styles and scrollbar marks
  move with the text as it is edited: an anchor stays with the text after it, a highlight
  keeps what remains of its text (text typed at its edges is not in it; it goes when all of
  it is deleted), a sign, an overlay or a scrollbar mark stays on its line, and line number
  styles with their lines.
- `get_info()`: `{ indent_style = "tabs"|"spaces", indent_width, tab_width, line_ending =
  "lf"|"crlf", encoding, readonly, text_width }`.
- `save(force)`: writes the buffer (`files`); `close(force)`: closes it (`force`: even with
  unsaved changes) (`windows`); `set_language(name)`: like `:lang` (`"text"` for none)
  (`config`).
- `set_annotations(list)` (focused buffer only): replaces the calling plugin's annotations
  drawn in the focused window for this buffer; the other plugins' stay. Each annotation has
  `char_idx` (anchor; it picks the line), `text`, and optionally `fg`/`bg` (`"#rrggbb"`),
  `style` (a theme key), `offset` (columns, 0-65535), `is_line` (a virtual line below the
  anchor's line instead of text after the end of the line), `virt_line_idx` (virtual lines
  with the same index share a row), `dropped_text` (shown instead of `text` when inline
  annotations do not fit and move to a line below) and `align`, where text after the end of
  the line goes: `"eol"` (the default: after the end, or on a line below when the line
  leaves too little room), `"right"` (against the window's right edge, over the text if the
  line reaches it; the next one to the left of it) or `"eol_or_right"` (after the end while
  it fits in the window there, else at the right edge: never moved below, never out of view,
  for a long line or one scrolled sideways). A field of the wrong type is an error.
  Annotations move with the text when it is edited. `set_annotations({})` clears them.
- `clear_annotations()`: removes the calling plugin's annotations of this buffer in every
  window (any buffer, focused or not) (`ui`).
- `find_all(pattern, options)`: the matches of the regex `pattern` in the buffer, like
  Helix's search finds them (multi-line; smart case per `search.smart-case`, unless
  `options.case_insensitive` is `true` or `false`): `{ { from = ..., to = ... }, ... }`
  (char indices, `to` exclusive), at most `options.max` (default 10 000). An invalid pattern
  is an error.

  ```lua
  local buffer = helix.buffer.get_current()
  buffer:set_text("one two\nTwo\n") -- needs `edit`
  local matches = buffer:find_all("two")
  assert(type(matches) == "table" and #matches == 2)
  assert(math.type(matches[1].from) == "integer" and matches[1].from == 4)
  assert(matches[1].to == 7 and matches[2].from == 8)
  local exact = buffer:find_all("Two") -- an uppercase letter: the case matters
  assert(#exact == 1 and exact[1].from == 8)
  ```
- `has_syntax()`: whether the buffer has a syntax tree (a language with a tree-sitter
  grammar) (`read`).
- The syntax tree (`read`; an error without one). A node is a table, a snapshot of the tree
  when it was asked: `{ type, named, missing, extra, has_error, from, to, start_byte,
  end_byte, start_line, start_col, end_line, end_col, child_count, named_child_count }`
  (`from`/`to` char indices, `to` exclusive; lines 1-based, columns 0-based in chars;
  `has_error`: the node is or contains a syntax error). A method given a
  node finds it again in the current tree by its range and type, and is an error once an
  edit removed it.
  - `syntax_root()`: the root node.
  - `syntax_node(char, options)`: the smallest named node at the char index (in the
    language injected there: the code of a Markdown fence is Rust's), or the smallest
    spanning `char..options.to`; `options.named = false` includes anonymous nodes (`(`,
    keywords).
  - `syntax_parent(node)`: the parent node, or `nil` for the root of the buffer's tree.
    The parent of the root of injected code is the node around it (the content of the
    Markdown fence), so `while node do node = buffer:syntax_parent(node) end` goes from any
    node to the root of the buffer. A parent with the type and the range of the node
    itself (an error node in an error node, in broken text) is skipped: a node table
    could not tell the two apart.
  - `syntax_children(node, options)`: the children, only the named ones with
    `options.named = true`.
  - `syntax_text(node)`: the text of the node.
  - `syntax_query(query, options)`: the matches of a tree-sitter query (the
    S-expressions of the `runtime/queries` files) in the buffer's language (its root
    layer), in the document's order: `{ { pattern = n, captures = { { name = "name", node =
    node }, ... } }, ... }` (`pattern` 1-based in the order of the query's patterns). Text
    predicates (`#eq?`, `#match?`, `#any-of?`...) are applied, others are ignored.
    `options.from`/`options.to` (char indices) limit it to a range, `options.max` to
    a number of matches (default 10 000). An invalid query is an error. Compiled queries
    are kept, so running one on every change costs only the matching.

  ```lua
  local buffer = helix.buffer.get_current()
  buffer:set_language("rust") -- needs `edit`
  buffer:set_text("fn main() {\n    let total = add(1, 2);\n}\n")
  local add = buffer:syntax_node(buffer:line_to_char(1) + 16)
  assert(type(add) == "table" and add.type == "identifier")
  assert(math.type(add.start_line) == "integer" and add.start_line == 2)
  assert(buffer:syntax_text(add) == "add")
  local call = buffer:syntax_parent(add)
  assert(call.type == "call_expression")
  assert(type(call.has_error) == "boolean" and call.has_error == false)
  local matches = buffer:syntax_query("(function_item name: (identifier) @name)")
  assert(#matches == 1 and matches[1].captures[1].name == "name")
  assert(buffer:syntax_text(matches[1].captures[1].node) == "main")
  ```
- `set_panel(panel)` (focused buffer only): shows a panel in the focused window, after the
  end of a line, drawn over the text: unlike annotations it takes no rows, so the lines
  below never move and the view does not scroll for it. `set_panel(nil)` removes it; a
  window has one panel (shared by all plugins). Helix lays it out again on every frame, so
  it follows edits of the line, resizes and scrolling. It starts after what plugins put
  after the end of the line on its row (annotations), never over it:
  - Beside the line, after an arrow, when at least `min_width` columns are left for the
    text; otherwise in a box under the line, from its first column. Long texts wrap; the
    rows after the first are drawn over the lines below, and the panel is cut off at the
    bottom of the window.
  - Fields: `char_idx` (anchor; it picks the line), `items` (a list of `{ text = ...,
    icon = ..., icon_fg = ... }`; only `text` is required), and optionally `footer` (a last
    line without icon), `fg`/`bg` (`"#rrggbb"`; default: the theme's `ui.popup`), `arrow`
    (`" ← "`), `under_arrow` (`"╰ "`, before the box under the line), `arrow_fg` (default:
    `bg`), `left_cap`/`right_cap` (drawn in `bg` around each row, e.g. powerline caps),
    `corners` (with them an item wrapped over several rows is one block, the corners on its
    first and last row and straight sides between, instead of a row with the caps for each
    of its lines; an item of one row keeps the caps. `"round"`: rounded with the radius of
    a rounded cap, drawn by the terminal as an image in each corner's cell where it has the
    kitty graphics protocol and `bg` is a `"#rrggbb"` color, square elsewhere; or the glyphs
    `{ top_left = ..., top_right = ..., bottom_left = ..., bottom_right = ... }`, drawn in
    `bg` like the caps, one left out being a square corner), `max_width` (the text wraps at
    this many columns at most; `0`, the default: at the edge of the window),
    `hidden` (`true`: not drawn for now, but kept, so Helix's own diagnostics in the corner
    of the view stay away; for a panel paused while a prompt is open, say),
    `min_width` (`30`) and `show_in_insert` (`false`: hidden in insert mode).
  - The anchor moves with the text when it is edited.
  - A notification's card is drawn over the windows: a panel that would go under one is
    laid out narrower, to end a column before the card (beside the line, or under it when
    that leaves fewer than `min_width` columns). When even that leaves it fewer than 30
    columns (a card about as wide as a small screen), the panel is not drawn until the
    notification goes.

### `helix.editor`

- `mode()`: `"normal"`, `"insert"` or `"select"`; `normal_mode()`, `insert_mode()`,
  `select_mode()` switch modes.
- `get_cursor()`: `{row, col}` of the primary cursor (0-based); `set_cursor(row, col)`.
- `move_cursor(direction, count)`: `"left"`, `"right"`, `"up"` or `"down"`, like `h`/`l`/`k`/`j`
  (extends the selections in select mode).
- `get_selections()`: the `{anchor, head}` char indices of the focused window's
  selections, and the index of the primary one (1-based); `set_selections(list, primary)`
  (clamped to the text; `primary` defaults to 1); `select_all()`.
- `undo()`, `redo()`: return whether anything changed.
- `execute_command(name, args)`: runs a typable command (`"write"`, `"vsplit"`, ...) with
  `args`, a table with one string per argument.
- `save(force)`, `save_all(force)`, `quit(force)`: `:write`, `:write-all` and `:quit` (with
  `!` when `force` is true). `quit` closes the focused window and exits Helix when it was the
  last one, unless buffers have unsaved changes and `force` is not set.
- `open(path, action)`: opens a file and returns its buffer; `action` is `"replace"`,
  `"split"`, `"vsplit"`, or omitted to load it in the background.
- `close()`: closes the focused window (not the last one: use `quit`).
- `focus()`: the focused window.
- `get_config()`: some editor settings (`scrolloff`, `mouse`, `cursorline`, ...).
- `get_register(name)`, `set_register(name, values)`: register contents as a table of
  strings.
- `last_search()`: the pattern of the last search (`/`, `n`, `*`, ...), or `nil`.
- `set_status(message, level)`: like `helix.ui.notify`.
- `run(name, count)`: runs a command of key bindings (`"move_line_down"`,
  `"goto_definition"`, `"file_picker"`; see the command palette), `count` times, like
  typing the count first. It needs `commands` and what the command needs: most need `edit`;
  `shell_*`, `dap_*`, `replay_macro` and `code_lens` need `shell`; splits, window moves and
  the commands that open other files need `windows`; pickers and popups need `ui`; the
  `explorer_*` ones `explorer`. Commands that wait for a key (`f`, `r`, ...) cannot be run.
- `get_option(key)`: a setting of `[editor]` as a Lua value (`"text-width"`,
  `"soft-wrap.enable"`, `"lsp"`), `nil` for none (`read`); `set_option(key, value)`: like
  `:set key value`, `value` a string as typed or a Lua value (`config`; the settings that
  run programs need `shell`).
- `get_cwd()` (`read`), `set_cwd(path)`: the working directory, like `:cd` (`config`).

### `helix.ui`

- `notify(message, level)`: a message; `level` is `"info"` (default), `"warning"` or
  `"error"`. `info(message)`, `warn(message)`, `error(message)`, `set_status(message)`.
- `prompt(message, default, function(input) end)`: asks for a line of text; the callback is
  not called when the prompt is cancelled.
- `confirm(message, function(confirmed) end)`: a yes/no question (`false` when cancelled).
- `picker{ items, on_select, title, prompt, columns, preview, dock }`: a picker over `items`
  and returns its handle. An item is a string, or a table with `text` (or `columns`, the text
  of each column), `path` or `buffer` to preview, `line`/`end_line` (1-based) to show in the
  preview, and anything else the plugin wants back (`data`, say). `on_select(item, action)`
  (required) gets the item chosen, the very value from `items`, and how: `"replace"`
  (`Enter`), `"hsplit"` (`C-s`), `"vsplit"` (`C-v`). `title` defaults to `Plugin`,
  `prompt` to `"Select:"`; `columns` names up to 8 columns (one without a header when
  omitted); `preview` defaults to whether an item has a `path` or `buffer`; `dock = true`
  shows it in the quickfix panel at the bottom instead of over the editor.
  - `handle:add(items)` adds items to the open picker (and to `items`, so they come back to
    `on_select` too); `handle:close()` closes it without a choice.
- `menu(items, function(item, action) end)`: the same picker with the default title and
  label.
- `set_style(scope, style)`: sets the style of a theme key (`"ui.statusline"`, `"keyword"`,
  `"diagnostic.error"`, or a new one like `"plugin.mark"` for `set_highlights`), written like
  in a theme ([styles](#styles)); it stays when the theme changes. `reset_style(scope)` brings
  the theme's own back.
- `get_style(scope)`: the theme's style of a key, written like in a theme (`{ fg, bg,
  modifiers, underline }`, colors as `"#rrggbb"`, a name such as `"light-blue"` or a palette
  index such as `"8"`, each field only when set), with the plugins' changes (`set_style`);
  `nil` when the theme does not set that key itself (no fall back to a broader one). A
  plugin can use a theme's colors when it has some for it, and its own otherwise (`read`):

  ```lua
  helix.ui.set_style("plugin.mark", { fg = "#010203", modifiers = { "bold" } })
  local mark = helix.ui.get_style("plugin.mark")
  assert(type(mark) == "table" and mark.fg == "#010203")
  assert(type(mark.modifiers) == "table" and mark.modifiers[1] == "bold")
  assert(mark.bg == nil)
  local none = helix.ui.get_style("plugin.unset")
  assert(none == nil)
  ```
- `get_theme()`, `set_theme(name)`, `get_terminal_size()` (`{width, height}` of the editor
  area), `redraw()`.
- `popup{ text | lines | markdown, title, position, max_width, max_height, persistent }`: a
  popup with plain `text`, styled `lines` (each line a string, or a list of strings and
  `{ text, ... }` segments with a [style](#styles)), or `markdown` (drawn like the hover
  documentation). `position` is `"cursor"` (default; next to it, like hover), `"center"`, or
  `{ row, col }` (its top left corner on the screen, 0-based). `max_width` and `max_height`
  limit its size (columns, rows of content). It closes with `Esc` and, unless `persistent`,
  with the next key; a persistent popup lets the keys through to the editor. Returns a
  handle: `handle:update(options)` shows other content (the same options),
  `handle:close()` closes it. One plugin popup is shown at a time: a new one replaces it
  (`ui`).
- `float{ buffer, title, width, height, position, focus, cursorline, cursor, keys,
  on_close }`: a floating window showing `buffer` in a frame over the windows (a list, a
  menu, a preview, a dashboard: the buffer is the plugin's to fill and update, drawn every
  frame with its syntax highlighting). `width`/`height` are the text's size (default 40 ×
  10, borders not counted, never larger than the editor); `position` is `"center"`
  (default), `"cursor"` (under the cursor, above it near the bottom) or `{ row, col }` (its
  top left corner, moved in to fit); `cursor` its cursor line (1-based, default 1),
  highlighted unless `cursorline = false`. A focused float (`focus`, default `true`; one at
  a time) takes the keys: its `keys` (`{ ["<ret>"] = function(ctx) end }`, one key each)
  run their function with `ctx = { float, line, buffer }` (its handle, its cursor line,
  1-based, and its buffer); else `j`/`k`, the arrows, `C-d`/`C-u`, the page keys, `g`/`G`
  and Home/End move its cursor line, `Esc` and `q` close it (running `on_close` with the
  same `ctx`), and the other keys do nothing. An unfocused float is only drawn: the keys go
  to the windows. Returns a handle: `id()`, `is_open()`, `is_focused()`, `get_cursor()`,
  `get_buffer()` (`read`); `focus(focused)` (`true` by default; `false` gives the keys
  back), `set_cursor(line)`, `update{ title, width, height, position }` (`title = false`
  removes it), `close()` (without `on_close`; returns whether it was open) (`ui`). A float
  goes when its buffer is closed. Styled with `ui.float` (its background, else
  `ui.popup`), `ui.float.border` and `ui.float.border.focused`.

  ```lua
  local list = helix.buffer.create("alpha\nbeta\ngamma\n") -- needs `edit`
  local picked = nil
  local float = helix.ui.float({
      buffer = list,
      title = "Pick one",
      width = 20,
      height = 3,
      keys = {
          ["<ret>"] = function(ctx)
              picked = ctx.buffer:get_line(ctx.line)
              ctx.float:close()
          end,
      },
  })
  assert(float:is_open() and float:is_focused())
  float:set_cursor(2)
  assert(math.type(float:get_cursor()) == "integer" and float:get_cursor() == 2)
  assert(float:close() == true and not float:is_open())
  ```
- `show_help()` is not implemented (raises an error).

Callbacks run later, after the current plugin code has returned. A prompt or picker that is
closed without a choice releases its callback without calling it (except `confirm`, which
gets `false`).

### `helix.window`

- `get_current()`, `list()`, `get_by_id(id)` (or `nil`): windows (`read`).
- `split(direction, buffer)`: splits the focused window (`"vertical"` or `"horizontal"`),
  showing `buffer` (default: the same one); returns the new window, which has the focus
  (`windows`).
- `dock(buffer, { side, size, focus })`: a window showing `buffer` along an edge of the
  screen, beside all the others: `side` `"left"` (default), `"right"`, `"top"` or
  `"bottom"`, `size` its width (default 30) or height (default 10) in cells, at most half
  the screen; it has the focus with `focus = true`. A sidebar or a bottom panel of the
  plugin: an ordinary window (closed with `window:close()`, resized like the others), whose
  buffer can have keys of its own (`helix.keymap.set(..., { buffer = buffer })`). Returns
  the window (`windows`).

  ```lua
  local outline = helix.buffer.create("fn main\nfn helper\n") -- needs `edit`
  local window = helix.window.dock(outline, { side = "right", size = 24 })
  assert(window:get_buffer():id() == outline:id() and not window:is_focused())
  local area = window:get_area()
  assert(math.type(area.width) == "integer" and area.width == 24)
  helix.keymap.set("normal", "<ret>", function()
      helix.ui.notify("jump to " .. outline:get_line(window:get_cursor().row + 1))
  end, { buffer = outline }) -- needs `keymaps`
  ```

Window methods (they raise an error once the window is closed):

- `id()` (the `window_id` of events), `get_buffer()`, `is_focused()`, `is_valid()`,
  `get_area()` (`{ x, y, width, height }` on the screen), `get_cursor()` (`{ row, col }`,
  0-based), `get_selections()` (and the primary index), `get_top_line()` (the first line
  shown, 0-based) (`read`).
- `set_cursor(row, col)`, `set_selections(list, primary)` (`edit`).
- `focus()`, `scroll_to(line)` (the first line shown), `set_buffer(buffer)`, `close()` (not
  the last window: use `helix.editor.quit`) (`windows`).

### `helix.keymap`

- `set(modes, keys, action, opts)`: binds `keys` in `modes` (`"normal"`, `"insert"`,
  `"select"` or a list of them) to `action`, a command as in `[keys]` of `config.toml`
  (`"move_line_down"`, `":write"`, `"@ihello<esc>"`, `"no_op"` to unbind) or a Lua function.
  `keys` is written like a macro: `"<space>z"`, `"gx"`, `"<C-s>"` (one named key may leave
  out the brackets: `"C-s"`). `opts.desc` is what the key help shows; `opts.language` (a
  language name or a list of them) makes the binding for the buffers of those languages only:
  the key keeps its meaning in the others, and follows the focused buffer; `opts.buffer` (a
  buffer) makes it for that buffer only (a plugin's buffer in a docked window), over the
  bindings for its language and for all; `opts.menu` names
  the menu the key is in (`"Tasks"` for the `<space>t` of `<space>tn`). It needs `keymaps`,
  and for a command what the command needs when the key is pressed (`":sh ..."` needs
  `shell`, a macro every permission): a plugin cannot make a key do what it may not do
  itself. A function runs as the plugin's code, with its permissions. A plugin may bind its
  own `:` commands, not another plugin's.
- `del(modes, keys)`: removes a binding the plugin set; the configured one is back. Returns
  whether there was one (`keymaps`).
- `list()`: the bindings of all plugins: `{ { plugin, mode, keys, command, desc, language,
  menu, buffer }, ... }` (`buffer` the id of the buffer it is for, `nil` for all) (`read`).

The bindings go over the keys of `config.toml` (also after `:config-reload`); a later
binding of the same keys replaces an earlier one, whichever plugin set it.
`:reload-all-plugins` removes them all before loading the plugins again.

### `helix.statusline`

Texts in the status line, drawn by Helix every frame (no plugin code runs while drawing).

- `set(id, { text, position, buffer, priority, ... })`: shows the plugin's segment `id`, or
  changes it (set it again with another `text` to update it). `position` is `"left"` (after
  the configured left elements), `"center"` or `"right"` (default; before the configured right
  elements). With `buffer`, it is shown only in the status lines of windows showing that
  buffer. Segments of a position are in `priority` order (default 0, lower first). A
  [style](#styles) goes over the status line's (`ui.statusline`) (`ui`).
- `remove(id)`: removes it, returns whether there was one; `clear()`: removes all of the
  plugin's (`ui`).
- `list()`: the segments of all plugins: `{ { plugin, id, text, position, priority } }`
  (`read`).

```lua
-- the time of the last save, and a counter of the changes since
local changes = 0
helix.on("buffer_changed", function()
    changes = changes + 1
    assert(math.type(changes) == "integer" and changes >= 1)
    helix.statusline.set("changes", { text = "Δ" .. changes, style = "warning" })
end)
helix.on("buffer_post_save", function()
    changes = 0
    local time = os.date("%H:%M")
    assert(type(time) == "string" and time:match("^%d%d:%d%d$"))
    helix.statusline.set("changes", { text = "saved " .. time, fg = "green" })
end)
```

### `helix.winbar`

A bar at the top of windows (above the breadcrumbs), like Neovim's `winbar`: plugins'
segments on its left, center and right, drawn by Helix every frame. A window has the bar
while a segment shows in it.

- `set(id, { text, position, window, buffer, priority, style, fg, bg, modifiers })`: shows
  (or changes) the plugin's segment `id`: `position` is `"left"` (default), `"center"` or
  `"right"`; `window` limits it to one window, `buffer` to the windows showing a buffer;
  segments of a side are ordered by `priority` (lower first), a space between them. In
  `text`, `{name}` (the file's name), `{path}` (relative to the working directory),
  `{modified}` (`[+]` when modified) and `{language}` are filled in for each window. The
  bar is styled with `ui.winbar` (`ui.winbar.inactive` in the windows without focus),
  the status line's styles when the theme has none (`ui`).
- `remove(id)`: removes the segment, returns whether there was one; `clear()`: removes all
  of the plugin's (`ui`).
- `list()`: the segments of all plugins: `{ { plugin, id, text, position, priority } }`
  (`read`).

```lua
-- the file of each window, and the language on the right of the focused one's
helix.winbar.set("file", { text = "{path}{modified}", style = "ui.text" })
helix.winbar.set("language", {
    text = "{language}",
    position = "right",
    window = helix.window.get_current(),
})
local segments = helix.winbar.list()
assert(type(segments) == "table" and #segments >= 2)
assert(segments[1].position == "left" and math.type(segments[1].priority) == "integer")
```

### Changes

The `changes` of a `buffer_changed` event are the edits made since the last one of the
buffer, in the order of the text, adjacent ones merged (a macro, a replace of every match or
a paste in many cursors gives one list). Each is `{ from, to, old_from, old_to, start_line,
end_line, old_start_line, old_end_line, text, removed }`: `from`/`to` the chars now there
(`to` exclusive, `from == to` for a deletion) and `start_line`/`end_line` their lines
(1-based, the last line the change touches), the `old_*` ones the same in the text before
the changes; `text` what is now there and `removed` what was. More than 1 000 changes are
given as one spanning them all. A handler that re-highlights or re-parses only what changed
uses these instead of the whole buffer.

```lua
local touched = {}
helix.on("buffer_changed", function(event)
    for _, change in ipairs(event.changes) do
        assert(math.type(change.start_line) == "integer" and change.start_line >= 1)
        assert(type(change.removed) == "string" and change.to - change.from == utf8.len(change.text))
        for line = change.start_line, change.end_line do
            touched[line] = true
        end
    end
end)
```

### `helix.completion`

Completion sources: a function of the plugin asked for items while you type, whose items join
the completion menu beside the language servers', the words and the snippets (dictionary words,
emoji, issue numbers, an AI model's suggestions...).

- `register_source{ name, complete, languages, triggers }`: `complete(ctx)` returns a list of
  items, each a string (its label, inserted as is) or `{ label, insert, kind, documentation }`
  (`insert` replaces the word before the cursor, `label` when not set; `kind` is shown at the
  right of the menu, the source's name when not set; `documentation` is Markdown shown beside
  the menu). `ctx` is `{ buffer, line (1-based), col (0-based, chars), prefix (the word before
  the cursor), before (the line up to the cursor), manual (asked with `C-x`) }`. `languages`
  (a language id or a list) limits the source to buffers of those languages; `triggers` (a
  string or a list) are characters that ask it right after they are typed. Without a trigger,
  a source is asked when a word is being typed, and with `C-x`. A source of the same name of
  the plugin is replaced (`ui`).
- `remove_source(name)`: removes the plugin's source; returns whether there was one (`ui`).
- `list_sources()`: every plugin's: `{ { name, plugin, languages, triggers } }` (`read`).

The function runs on the editor's thread while you type, with the time limit: keep it quick
(filter a list in memory). The menu filters the items by what is typed as usual; an error in
the function is logged and the source skipped.

```lua
local words = { "crimson", "cyan", "coral" }
helix.completion.register_source({
    name = "colors",
    languages = { "markdown", "css" },
    complete = function(ctx)
        assert(type(ctx.prefix) == "string" and math.type(ctx.line) == "integer")
        local items = {}
        for _, word in ipairs(words) do
            if word:sub(1, #ctx.prefix) == ctx.prefix then
                table.insert(items, { label = word, documentation = "a color" })
            end
        end
        return items
    end,
})
local sources = helix.completion.list_sources()
assert(type(sources) == "table" and #sources >= 1 and sources[1].name == "colors")
```

### Styles

A style is written like in a theme: `fg` and `bg` (a color name such as `"red"` or
`"light-blue"`, or `"#rrggbb"`), `modifiers` (`{ "bold", "italic", "underlined", ... }`),
`underline` (`{ style = "curl", color = "red" }`), and `style`, a theme key the others go over:
`{ style = "comment", modifiers = { "bold" } }`.

### `helix.quickfix`

The quicklist, shown in the quickfix panel at the bottom (`:copen`, see
[Quicklist](./quicklist.md)).

- `set(items, open)`: replaces the quicklist with `items`, each `{ path = ... }` or
  `{ buffer = ... }` with `line`, `end_line` (1-based; `line` defaults to 1) and `text`;
  shows it in the panel when `open` is true (`edit`, and `ui` to open).
- `add(item)`, `clear()` (`edit`); `get()`: the entries, as given to `set` (`read`).
- `open()`: shows the quicklist in the panel; `close()`: closes the panel (`ui`);
  `is_open()` (`read`).

A plugin's own list can also go in the panel: `helix.ui.picker{ ..., dock = true }`.

What a plugin adds to the panel itself, whatever list it shows (a search, diagnostics,
references, the quicklist), needs the `quickfix` permission:

- `add_action{ key, desc, run }`: `key` (one key, `"x"`, `"C-y"`), while the panel has the
  focus, runs `run(entry)` with the row under the cursor: `{ path | buffer, line, end_line,
  text }` (lines 1-based, `text` the row as shown). The panel's own keys (`j`, `k`, `g`, `G`,
  `Enter`, `o`, `/`, `q`, `Esc`, `C-s`, `C-v`, `C-t`, `C-q`, `C-w`, `C-h`, `C-l`, `:`,
  `Space`) keep their meaning. `remove_action(key)` removes the calling plugin's;
  `list_actions()` lists all plugins' as `{ key, desc, plugin }` (`read`).
- `decorate{ path, line, text, fg, style }`: a mark at the right of the rows pointing at
  `line` (1-based) of `path`, in `fg` (`"#rrggbb"`) or the theme key `style`; without `text`
  the calling plugin's mark there goes. `clear_decorations()` removes the calling plugin's.

```lua
-- `x` on a row: its location in the status line
helix.quickfix.add_action({ key = "x", desc = "Show the location", run = function(entry)
  helix.ui.notify(tostring(entry.path) .. ":" .. entry.line)
end })
helix.quickfix.decorate({ path = "/src/lib.rs", line = 12, text = "FAIL", style = "error" })
```

### `helix.explorer`

- `is_open()`, `is_focused()`, `get_root()`, `get_selected()` (the path under the cursor;
  `nil` until the explorer was shown) (`read`).
- `open()`, `close()`, `focus()`, `refresh()` (reads the folders again), `reveal(path)` (shows
  the explorer with the cursor on `path`, the folders above it expanded) (`explorer`).
- `decorate(path, { text, fg, style, name = { fg, style }, after = { text, fg, style } })`:
  what the calling plugin shows on the row of `path`: `text` at its right, left of the git
  marker; a color for the name (`name`); a text right after the name (`after`). Colors are
  `fg` (`"#rrggbb"`) or the theme key `style`. Each plugin's decoration is its own: the texts
  of several plugins are all shown (at the right, the first ones that fit), the name takes the
  color of the last one that set one. `decorate(path, nil)` removes the calling plugin's;
  `clear_decorations()` all of them (`ui`).
- `add_action{ key, desc, run }`: `key` (one key) in the explorer, while it has the focus,
  runs `run(entry)` with the entry under the cursor, `{ path, is_dir }` (`explorer`). The
  tree's own keys keep their meaning (including the ones the user moved there in
  `[keys.explorer]`); an action takes a key the tree leaves to the editor's keymap (so
  binding `j` or `k` would take them from moving in the tree). A key the user turned off with
  `no_op` in `[keys.explorer]` reaches no plugin action either.
  `remove_action(key)`, `list_actions()` as for the quickfix panel.

What the explorer does to files is heard of with the `file_create`, `file_rename`,
`file_copy` and `file_delete` events, its cursor with `explorer_select`, and the files opened
from it with `explorer_open`.

```lua
helix.explorer.add_action({ key = "y", desc = "Copy the path", run = function(entry)
  helix.editor.set_register("+", { entry.path })
end })
helix.explorer.decorate("/src/main.rs", {
  name = { style = "warning" }, after = { text = "(3)", style = "comment" }, text = "12 KB",
})
```

### `helix.diff`

The side-by-side diffs (see [Diffs](./diff.md)). Everything needs the `diff` permission.

- `get(window)`: the diff `window` is a side of (default: the focused window), or `nil`:
  `{ left, right, left_window, right_window, title, path, git, changes }`. `left` and
  `right` are buffers (the left one, the old version, is read-only), `title` the left side's
  (`"HEAD"`, `"suggested"`...), `path` the right side's file, `git` `"HEAD"` or `"index"` for a
  diff against git (`nil` otherwise). Each change is `{ index, kind, left_line, left_count,
  right_line, right_count, stage }`: `kind` is `"added"`, `"removed"` or `"changed"`, lines
  1-based (a side with no lines has its count 0 and its line where they would be), `stage`
  `"staged"`, `"unstaged"` or `"partly"` against `HEAD`. `window` is a window or a window id
  (the `*_window_id` of the events).
- `list()`: all the diffs shown. `change(window)`: the change under the cursor, or `nil`.
- `mark(index, { text, fg, style }, window)`: a mark of the calling plugin on change `index`,
  at the left edge of the connector on the change's first row (the stage marks are at its
  right edge). Marks last until the changes are worked out again: set them again on
  `diff_update`. `mark(index, nil)` removes it, `clear_marks(window)` removes the calling
  plugin's (of every diff without `window`).
- `add_action{ keys, desc, run }`: keys (a sequence: `"<space>e"`) of the diff views in
  normal mode, after [`[editor.diff.keys]`](./diff.md); `run(diff)` gets `get()` of the
  focused diff with `diff.change`, the change under the cursor. `remove_action(keys)`,
  `list_actions()` as for the quickfix panel.
- `open{ buffer, text, title }`: shows `buffer` (default: the focused one) beside `text`, on
  the left, read-only, titled `title`; returns the diff. `>>` (`apply-left-to-right`) then
  copies a change of `text` into the buffer: a plugin can offer an edit to take change by
  change. `close(window)` closes a diff; returns whether there was one.

The two sides are ordinary buffers: `set_highlights`, `set_signs` and annotations draw on
either side's lines, the old one too.

```lua
helix.on("diff_update", function(e)
  local diff = helix.diff.get(e.right_window_id)
  for _, change in ipairs(diff.changes) do
    if change.right_count > 20 then
      helix.diff.mark(change.index, { text = "!!", style = "warning" }, e.right_window_id)
    end
  end
end)
helix.diff.add_action({ keys = "<space>e", desc = "Explain the change", run = function(diff)
  local lines = diff.right:get_text() -- ...
  helix.ui.notify(diff.change.kind .. " at line " .. diff.change.right_line)
end })
```

### `helix.fs`

Plugins cannot read or write files themselves (`io` is not available), but may ask about
paths (`read`). A relative path is relative to the working directory; `~` is expanded.

- `exists(path)`: whether a file or directory is there; `is_dir(path)`: whether it is a
  directory.

```lua
local here = helix.editor.get_cwd()
local exists = helix.fs.exists(here)
assert(type(exists) == "boolean" and exists == true)
local is_dir = helix.fs.is_dir(here)
assert(type(is_dir) == "boolean" and is_dir == true)
local missing = helix.fs.exists(here .. "/no such file")
assert(type(missing) == "boolean" and missing == false)
```

### Timers

- `helix.defer(ms, fn)`: runs `fn` once, `ms` milliseconds from now (`0`: as soon as the
  running plugin code has returned); returns the timer's id.
- `helix.every(ms, fn)`: runs `fn` every `ms` milliseconds (10 at least) until cancelled;
  returns its id. While the editor is busy, a firing that is due waits, and the ones after it
  are not queued up behind it.
- `helix.cancel(id)`: stops a timer of the plugin; returns whether it was running.
- `helix.now()`: milliseconds (with a fractional part) from a fixed moment, on a clock that
  only goes forward: how long something took, or how far an animation has got whatever
  firings of its timer were skipped.

  ```lua
  local started = helix.now()
  assert(type(started) == "number" and started >= 0)
  assert(helix.now() >= started)
  ```

The functions run on the editor's thread like event handlers (with the editor and the time
limit). `:reload-all-plugins` stops every timer.

### `helix.process`

Programs run in the background; their result comes to a callback (`shell`).

- `run({ program, arg, ... }, options, function(result) end)`: runs `program` with the
  arguments (no shell in between). `options` (may be left out) has `cwd`, `stdin` (a string
  written to the program's input), `env` (`{ NAME = "value" }`, added to Helix's environment)
  and `timeout` (milliseconds, default 60000; the program is killed after it).
- `shell(command_line, options, function(result) end)`: the same with the configured shell
  (`shell` of `[editor]`, `sh -c` by default).

`result` is `{ success, code, stdout, stderr, timed_out, truncated, error }`: `code` is the
exit code (`nil` when the program was killed by a signal), `stdout` and `stderr` are its
output (each cut at 16 MiB, then `truncated` is true), `error` says why the program could not
run (`success` is false then).

```lua
helix.register_command{ name = "git-branch", handler = function()
    helix.process.run({ "git", "branch", "--show-current" }, function(result)
        assert(type(result.success) == "boolean" and type(result.stdout) == "string")
        if result.success then
            local branch = result.stdout:gsub("%s+$", "")
            assert(type(branch) == "string")
            -- (empty on a detached HEAD)
            if branch ~= "" then
                helix.statusline.set("branch", { text = branch, position = "left" })
            end
        end
    end)
end }
```

### `helix.lsp`

- `get_clients()`: `{ {name = ..., id = ...}, ... }` for all running language servers.
- `request(method, params, options, function(result, error) end)`: sends a request to a
  language server of `options.buffer` (default: the focused buffer), the one named
  `options.server` or its first (`options` may be left out). The answer comes to the callback:
  `result` (`nil` for none) or `error` (a string). Requests that only read (`textDocument/*`,
  `workspace/symbol`) need `read`; the others need `shell`.
- `notify(method, params, options)`: sends a notification (`shell`).
- `position_params(options)`: `{ textDocument = { uri }, position = { line, character } }` of
  the focused window's cursor, in the position encoding of the server (`options.server`, or
  the first): the params of most `textDocument/*` requests.

```lua
helix.register_command{ name = "hover-status", handler = function()
    helix.lsp.request("textDocument/hover", helix.lsp.position_params(), function(result, err)
        assert(err == nil or type(err) == "string")
        if result then
            local contents = result.contents
            local text = type(contents) == "table" and (contents.value or contents[1]) or contents
            assert(type(text) == "string")
            helix.ui.popup{ markdown = text }
        end
    end)
end }
```

### `helix.log`

- `info(msg)`, `warn(msg)`, `error(msg)`, `debug(msg)`, `trace(msg)`: write to the Helix log
  (`:log-open`; start Helix with `hx -v` for debug messages).

## Search lenses (`hlslens`)

`contrib/plugins/hlslens` shows, after a search (`/`, `?`, `n`, `N`, `*`, ...), a lens at the
end of the line of each match in view: `[3/12]` for the nearest match (its index and the
number of matches) and `[5]` for the others, with the matches highlighted. The lenses follow
the cursor, scrolling and edits until `:hlslens-stop` (like Vim's `:nohlsearch`) or the next
search. Its commands need the `commands` permission:

```toml
[[plugins.plugins]]
name = "hlslens"
permissions = ["commands"]   # :hlslens-stop, -start, -toggle, -enable, -disable
config = { calm_down = true, near_lens = "[{index}/{total}]", lens = "[{arrow}{index}]" }
```

| Setting | Description | Default |
| --- | --- | --- |
| `auto_enable` | Lenses after every search; `false`: only after `:hlslens-enable` | `true` |
| `calm_down` | Remove them once the cursor leaves the matches, or on an edit | `false` |
| `nearest_only` | A lens on the nearest match only | `false` |
| `near_lens`, `lens` | The text of the nearest match's lens and of the others': `{index}`, `{total}`, and `{arrow}` (`▲` above the nearest match, `▼` below) | `"[{index}/{total}]"`, `"[{index}]"` |
| `near_lens_style`, `lens_style` | Their theme keys | `"ui.cursor.match"`, `"ui.virtual"` |
| `near_match_style`, `match_style` | The theme keys of the nearest match and the others (`""`: not highlighted) | `"ui.cursor.match"`, `"ui.highlight"` |
| `per_line` | A line with several matches: `"one"` lens (the nearest match's, or the line's first), `"all"` of them, or `"count"`: one and how many more (`[2/4] +1`) | `"one"` |
| `more` | What `"count"` adds to the lens (`{count}`) | `" +{count}"` |
| `incsearch` | Lenses while the search is typed, for what is typed so far (Esc brings back those of the last search) | `true` |
| `align` | Where the lenses go (see `set_annotations`): after the end of the line, or at the window's right edge when the line is too long | `"eol_or_right"` |
| `padding` | Columns between the end of the line and the lens, beyond the one Helix leaves | `0` |
| `max_matches` | Matches counted at most (the total then reads `10000+`) | `10000` |

The lenses follow the search as it is typed (from the `prompt_change` event), and a lens
whose line is longer than the window stays in view at its right edge (an annotation with
`align = "eol_or_right"`).

## Inline diagnostics (`inline-diagnostic`)

`contrib/plugins/inline-diagnostic` shows the diagnostics of the cursor line in a panel
after the end of the line, like
[tiny-inline-diagnostic.nvim](https://github.com/rachartier/tiny-inline-diagnostic.nvim):
the most severe first, with a colored bullet each, long messages wrapped, drawn over the
text so that no line moves. Turn off Helix's own end-of-line diagnostics so they are not
shown twice:

```toml
[editor]
end-of-line-diagnostics = "disable"

[[plugins.plugins]]
name = "inline-diagnostic"
config = { other_lines = true }
```

Each diagnostic is one shape. A message that fits on one row is a pill with the rounded
caps (`left_cap`, `right_cap`). A message wrapped over several rows (at `max_width`
columns) is a single block with rounded corners (`corners = "round"`): the terminal draws
the corners as small images where it has the kitty graphics protocol (kitty, Ghostty,
WezTerm), and the block is a plain rectangle in other terminals. A notification never
covers the panel: the panel narrows to end before its card, or waits for it to go on a
screen too small for both. A full configuration,
with the settings left at their defaults commented out:

```toml
[[plugins.plugins]]
name = "inline-diagnostic"
[plugins.plugins.config]
panel_bg = "#9ac1c3"        # panel background, a "#rrggbb" color (needed for rounded corners)
panel_fg = "#1e1e2e"        # panel text: dark on a light background, light on a dark one
error_color = "#f38ba8"     # the bullets' colors, by severity
warning_color = "#f9e2af"
info_color = "#a6e3a1"
hint_color = "#89b4fa"
# corners = "round"         # a wrapped message: one rounded block ("square": a plain
#                           #   rectangle; false: rounded caps on every row)
# max_width = 60            # columns a message wraps at (0: only at the window's edge)
# left_cap = "\uE0B6"       # ends of a one-row message: rounded (needs a Nerd Font);
# right_cap = "\uE0B4"      #   " " for square ends
# bullet = "●"
# arrow = "←"               # from the line to the panel beside it
# arrow_dropped = "╰"       # from the line to the panel under it (no room beside)
# max_lines = 4             # diagnostics shown before "+N more"
# show_in_insert = false
# other_lines = false
```

For rectangles everywhere: `left_cap = " "`, `right_cap = " "` and `corners = "square"`.

| Setting | Description | Default |
| --- | --- | --- |
| `panel_bg`, `panel_fg` | The panel's colors | `"#cba6f7"`, `"#1e1e2e"` |
| `error_color`, `warning_color`, `info_color`, `hint_color` | The bullets' colors, by severity (and of the other lines' messages) | `"#ff6b6b"`, `"#ffd93d"`, `"#6bcb77"`, `"#4d96ff"` |
| `arrow`, `arrow_dropped` | The arrow from the line to the panel beside it, and to the panel under it | `"←"`, `"╰"` |
| `bullet`, `left_cap`, `right_cap` | The bullet, and the caps on either side of a message of one row (`" "` for square ends) | `"●"`, and the powerline rounded caps U+E0B6 and U+E0B4 |
| `corners` | One diagnostic is one shape: a message wrapped over several rows is a single block, not a row with the caps for each of its lines. `"round"`: its corners are rounded like the caps, drawn by the terminal where it has the kitty graphics protocol (kitty, Ghostty, WezTerm; `panel_bg` has to be a `"#rrggbb"` color), and it is a plain rectangle elsewhere. `"square"`: a plain rectangle everywhere. A table: glyphs for the corners, in the panel's color, such as the block elements `{ top_left = "▟", top_right = "▙", bottom_left = "▜", bottom_right = "▛" }`. `false`: no block, every row of a message has the caps | `"round"` |
| `max_width` | Columns of the messages at most: they wrap there, also in a window with more room to its edge. `0`: only at the edge | `60` |
| `max_lines` | Diagnostics shown before `+N more` | `4` |
| `min_width` | Fewer columns than this left beside the line put the panel under it | `30` |
| `show_in_insert` | Show the panel in insert mode too | `false` |
| `show_in_prompt` | Show the panel while a prompt is open too (a search moves the cursor from match to match as it is typed). Otherwise it is hidden from the frame that shows the prompt, a command line in a popup included | `false` |
| `other_lines` | The other lines in view show their most severe diagnostic after their end, in one line in the color of its severity, with `(+N)` for the others (tiny-inline-diagnostic's `multilines`) | `false` |
| `other_lines_width` | Columns of such a message, at most (cut with `…`) | `60` |
| `other_lines_align` | Where they go (see `set_annotations`): `"eol_or_right"` (after the end of the line, or at the window's right edge on a line too long for it), `"right"` or `"eol"` | `"eol_or_right"` |

The panel starts after the lenses of `hlslens` on the cursor line, rather than covering them.

## Task lists (`plaintasks`)

`contrib/plugins/plaintasks` makes the `.todo`, `.tasks`, `.taskpaper`, `.todolist` and
`TODO` files (the `plaintasks` language) task lists like Sublime Text's
[PlainTasks](https://github.com/aziz/PlainTasks), and reads and writes PlainTasks's files:

```
Errands:
 ☐ buy milk @today
 ☐ pay the rent @due(24-12-01 10:00) @high
 ✔ call the bank @done (24-11-13 18:00)
 ✘ fix the bike @cancelled (24-11-13 18:05)
   a note under a task
--- ✄ -----------------------
```

A line ending with a colon is a project (indent to nest them); a task starts with a bullet
(`☐`, `-`, `[ ]`...; done `✔`, `+`, `[x]`; cancelled `✘`, `x`, `[-]`); other lines are
notes. Tags start with `@`: `@today`, `@critical`, `@high` and `@low` stand out, `@due(...)` is
marked past, soon or invalid, with the time left after the line.

It needs these permissions:

```toml
[[plugins.plugins]]
name = "plaintasks"
permissions = ["edit", "commands", "keymaps", "windows", "files"]
config = { open_tasks_bullet = "☐" }
```

`windows` is for opening links and `files` for archiving to a file; without them the other
commands still work.

The keys work in task lists only (other buffers keep theirs), in normal and select mode
(`C-ret`, `C-S-ret`, `C-d` and `A-c` in insert mode too, while typing a task), and in the
`<space>t` menu (which takes the place of the todo picker in task lists). Each is also a
`:tasks-*` command, so without its key it is at hand: `:tasks` and Tab lists them (with each
one's help below the command line), and the command palette (`<space>?`) has them with their
keys:

| Key | Menu | Command | What it does |
| --- | --- | --- | --- |
| `C-ret` | `n` | `:tasks-new` | A new task under the line (a note becomes a task) |
| `C-S-ret` | `N` | `:tasks-new-with-date` | The same, with `@created(date)` |
| `C-d` | `d` | `:tasks-complete` | Done (with `@done (date)`), or back to pending |
| `A-c` | `c` | `:tasks-cancel` | Cancelled (with `@cancelled (date)`), or back to pending |
| `C-S-a` | `a` | `:tasks-archive` | Moves the done and cancelled tasks under `Archive:` at the end, each with its project (`@project(Work / Errands)`) |
| `C-S-o` | `A` | `:tasks-archive-to-file` | Moves the line and the lines under it to `name_archive.todo` |
| `C-r` | `p` | `:tasks-goto-project` | A picker of the projects |
| `C-S-r` | `t` | `:tasks-goto-tag` | A picker of the tags of the tasks to do |
| | `u` | `:tasks-due` | A picker of the tasks with a due date, overdue first |
| `A-o` | `o` | `:tasks-open-link` | Opens the file the line links to: `./notes.md:11:8`, `./src/main.rs>main`, `[plan](docs/plan.md)`, `[[plan.md::12]]` |
| `C-S-u` | `O` | `:tasks-open-url` | Opens the URL under the cursor (`https://...`, `<skype:nick>`) with `:open-url` |
| `F4` | `D` | `:tasks-add-due` | Adds `@due()`, the cursor in it |
| `F5`, `F7` | `s`, `S` | `:tasks-sort`, `:tasks-sort-descending` | Sorts the tasks of the project by due date, then priority |
| | `r` | `:tasks-recalculate` | Works out the time spent again |
| | `y` | `:tasks-copy-stats` | Copies the statistics |
| | | `:tasks-new-document` | A new task list |

Terminals send `C-ret`, `C-S-ret` and the `C-S-` keys only with the kitty keyboard protocol
(kitty, WezTerm, Ghostty, foot...); the `<space>t` menu works everywhere.

Tab in insert mode:

- after `t`, `c`, `h`, `l`, `s`, `tg`, `cr`, `d`: `@today`, `@critical`, `@high`, `@low`,
  `@started`, `@toggle`, `@created`, `@due( )`;
- after `@started`, `@toggle` or `@created`: the date. A task done or cancelled with
  `@started` gets the time it took, `@lasted(2:30)` (`@wasted` when cancelled); each
  `@toggle` pauses or resumes it. A project done gets `@total` of its tasks;
- in `@due(...)`: a short date expanded: `@due(5)` (the 5th), `@due(2-3 10:)`,
  `@due(+)` (tomorrow), `@due(+3w)`, `@due(+2:)` (in two hours), `@due(++)` (a day after
  `@created`); while the cursor is in a short date, what it stands for shows after the line;
- `--`: a separator, `--- ✄ -----------------------`;
- on a tag of a done or cancelled task: the time spent worked out again;
- otherwise what Tab does without the plugin (`tab_fallback`).

The status line shows the statistics of the list: `2/3 done (66%) ■■■■■■■□□□ Last task @done
(24-11-13 18:00)`.

| Setting | Description | Default |
| --- | --- | --- |
| `languages` | The languages of the buffers that are task lists | `["plaintasks"]` |
| `open_tasks_bullet`, `done_tasks_bullet`, `cancelled_tasks_bullet` | The bullets of new, done and cancelled tasks | `"☐"`, `"✔"`, `"✘"` |
| `before_tasks_bullet_margin`, `tasks_bullet_space` | Spaces before the bullet of a task that is not indented, and after a bullet | `1`, `" "` |
| `taskpaper_compatible` | TaskPaper's format: `-` bullets, `@done(date)` | `false` |
| `date_format`, `before_date_space` | The stamps' dates (strftime) and the space before them | `"(%y-%m-%d %H:%M)"`, `" "` |
| `done_tag`, `done_date` | Whether the stamps have `@done`/`@cancelled`, and the date | `true`, `true` |
| `header_to_task` | "New task" on a project turns it into a task | `false` |
| `archive_name`, `project_tag`, `new_on_top` | The archive's project, `@project(...)` after archived tasks (`false`: their project before), the latest first | `"Archive:"`, `true`, `true` |
| `archive_org_filemask` | The file of "archive to file" (`{dir}`, `{sep}`, `{base}`, `{ext}`) | `"{dir}{sep}{base}_archive{ext}"` |
| `decimal_minutes` | The time spent as hours, `1.50`, not `1:30` | `false` |
| `highlight_past_due`, `highlight_due_soon` | Mark the due dates; hours before a due date that make it soon | `true`, `24` |
| `show_remain_due`, `due_remain_format`, `due_overdue_format` | The time left after the lines with a due date | `true`, `"{time} remaining"`, `"{time} overdue"` |
| `due_preview` | What a short `@due(...)` at the cursor stands for | `true` |
| `icon_past_due`, `icon_due_soon`, `icon_misformatted`, `icon_critical`, `icon_high`, `icon_low`, `icon_today` | Gutter signs (`""`: none) | `"●"`, `"•"`, the others `""` |
| `stats_format` | The statistics: `$o` pending, `$d` done, `$c` cancelled, `$n` done and cancelled, `$a` all, `$percent`, `$progress`, `$last`, and `{{regex}}` (pending/done/cancelled of the tasks it matches) | `"$n/$a done ($percent%) $progress Last task @done $last"` |
| `stats_ignore_archive`, `bar_full`, `bar_empty`, `replace_stats_chars` | Leave the archive out; the progress bar; replacements for "copy statistics" (`[["■", "="]]`) | `false`, `"■"`, `"□"`, `[]` |
| `keys` | The keys of the actions (`new`, `new_with_date`, `complete`, `cancel`, `archive`, `archive_to_file`, `goto_project`, `goto_tag`, `open_link`, `open_url`, `add_due`, `sort`, `sort_descending`): a key, a list, or `false` | see the table above |
| `menu_key` | The menu's key (`false`: none) | `"<space>t"` |
| `tab`, `tab_fallback` | Tab's expansions, and what Tab does otherwise | `true`, `"smart_tab"` |
| `styles` | Styles of the parts over the defaults, written like in a theme: `project`, `note`, `bullet`, `done`, `done.bullet`, `cancelled`, `cancelled.bullet`, `tag`, `today`, `critical`, `high`, `low`, `due.past`, `due.soon`, `due.invalid`, `due.remain`, `due.overdue`, `separator`, `url`, `bold`, `italic` | |

Links are looked for next to the task list, then in the working directory (PlainTasks also
searches the project's folders).

## The block around the cursor (`pile`)

`contrib/plugins/pile` has the `chunk` and `line_num` parts of
[hlchunk.nvim](https://github.com/shellRaining/hlchunk.nvim). `chunk` draws the block of code
around the cursor (a function, a loop, an `if`, an object...) with a line down its left side,
joined to its first and last lines, over their indentation and never over the code:

```
for item in list {
╭───if item.ready {
│       item.run();
╰──>}
}
```

It is in the error colour when the block has a syntax error. `line_num` colours the numbers
of the block's lines. Each part is on or off on its own:

```toml
[[plugins.plugins]]
name = "pile"
permissions = ["commands"]   # :pile-enable, :pile-disable, :pile-toggle
config = { chunk = { enable = true, delay = 0 }, line_num = { enable = true } }
```

| `chunk` setting | Description | Default |
| --- | --- | --- |
| `enable` | Draw the block | `true` |
| `style`, `error_style` | The line's [style](#styles) (a table, a colour `"#806d9c"` or a theme key), and its style when the block has a syntax error. A table can also have `line_color` (or `lineColor`; over `fg`), `thickness` and `double` (below). A style without a colour or a theme key (`{ thickness = 3 }`) keeps the theme's colour or hlchunk's. `style` can also be hlchunk's list of the two | the theme's `pile.chunk` and `pile.chunk.error` when it sets them, else `{ fg = "#806d9c" }` and `{ fg = "#c21f30" }` |
| `error_sign` | Use `error_style` for a block with a syntax error | `true` |
| `use_treesitter` | Find the block in the syntax tree; `false` (or a buffer without one): between the braces `{`, `}` around the cursor, up to 2 000 lines each way | `true` |
| `chars` | `horizontal_line`, `vertical_line`, `left_top`, `left_bottom`, `right_arrow`, over those of the line's thickness | those of thickness 1: `"─"`, `"│"`, `"╭"`, `"╰"`, `">"` |
| `duration` | Milliseconds the animation takes (from the first line's code to the corner, down, to the arrow; hlchunk's is `200`); `0`: not animated, another block is drawn at once, in the frame of the key that moved the cursor | `0` |
| `delay` | With an animation (`duration` above `0`): milliseconds the cursor rests before another block is drawn, one it moved to with a key, a click, or a scroll taking it along (`C-d`); `0`: at once, not animated. An edit, or another window or buffer, always draws at once | `300` |
| `fps` | Frames a second the animation draws, at most. Every frame is the whole editor drawn again, so there are no more than show something new: one a cell at most, and none for the part of the line above and below the screen, which is there from the first frame. `60` is as smooth as a terminal gets, at twice the work | `30` |
| `gradient` | The line in the colours of [`[editor.gradient-borders]`](./editor.md) (`start-color`, `middle-color`, `end-color`), from the first line's code (the start colour), down, to the arrow (the end colour), over `style`'s colour; a block with a syntax error keeps `error_style`. The colours follow `:set` and `:config-reload` | `false` |
| `max_file_size` | Buffers larger than this (in characters) are left alone | `1048576` |
| `exclude_languages` | Languages left alone, e.g. `{ "markdown" }` | `{}` |
| `textobject` | A key selecting the lines of the block, e.g. `"A-c"` (needs the `keymaps` and `edit` permissions) | `""` (none) |
| `node_types` | The syntax nodes that make a block: Lua patterns of their types | hlchunk's (`"class"`, `"^func"`, `"method"`, `"^if"`, `"while"`, `"for"`, `"switch"`, ...) and a few more: `"case"` (a case of a switch is a block of its own, inside the switch's), `"arrow_function"` and `"generator_function"` (JavaScript's and TypeScript's `() => { ... }` and `function* () { ... }`), Rust's, Go's and others' (`"impl"`, `"struct"`, `"loop"`, `"closure"`, ...) |

| `line_num` setting | Description | Default |
| --- | --- | --- |
| `enable` | Colour the numbers of the block's lines | `false` |
| `style` | Their [style](#styles): a table (with `line_color` too, and `modifiers`), a colour or a theme key, e.g. `{ line_color = "#96adc9", modifiers = ["bold"] }` | the theme's `pile.line_num` when it sets it, else `{ fg = "#806d9c" }` |
| `use_treesitter`, `max_file_size`, `exclude_languages` | As for `chunk` | `true`, `1048576`, `{}` |

The line is a single line, `thickness` in `style` from 1 to 5: thin and rounded
(1, `─ │ ╭ ╰`), heavy (2, `━ ┃ ┏ ┗`), half blocks (3, `▄ ▐ ▗ ▝ ▀`), half and full blocks
(4, `▄ █ ▀`), full blocks (5). `double = true` makes it a double line (`═ ║ ╔ ╚`), whatever
the thickness. `error_style` can have its own `thickness` and `double` for a block with a
syntax error. With `gradient = true` the line takes the gradient borders' colours and its
`line_color` is left aside; the thickness and `double` stay:

```
thickness = 1      thickness = 2      thickness = 3      double = true
╭───if ready {     ┏━━━if ready {     ▗▄▄▄if ready {     ╔═══if ready {
│       run();     ┃       run();     ▐       run();     ║       run();
╰──>}              ┗━━>}              ▝▀▀>}              ╚══>}
```

```toml
config = { chunk = { enable = true, gradient = false, style = { line_color = "#ffc900", thickness = 3 } } }
config = { chunk = { enable = true, style = { line_color = "#ffc900", double = true } } }
```

The colours are the settings' styles, else a theme's own: `pile.chunk`, `pile.chunk.error`
and `pile.line_num` in a theme give the line, the line of a block with a syntax error and the
line numbers (the `simplelight` and `simpledark` themes set them: the line in a grey, the
others in their strongest ink and bold), else hlchunk's violet and red. The line drawn and
the line numbers in colours of your own, or the line in the gradient borders' colours:

```toml
config = { chunk = { style = "#5f87af" }, line_num = { enable = true, style = { fg = "#5f87af", modifiers = ["bold"] } } }
config = { chunk = { gradient = true } }   # with [editor.gradient-borders] start-color, end-color
```

`:pile-enable`, `:pile-disable` and `:pile-toggle` switch both parts, or the one named
(`:pile-toggle chunk`, `:pile-disable line_num`); `:pile-status` says which parts are on and
the lines of the block around the cursor. Changed settings take effect with `:config-reload`.
A setting of the wrong type or an unknown one is reported when the plugin loads, and its
default used; the parts it starts with are written to the log (`:log-open`).

The block is the smallest node over several lines around the cursor whose type matches
`node_types` (the code of a Markdown fence is its language's); with the cursor in the
indentation of a line, around the line's code. The line is drawn in the
column a level of indentation left of the block's first and last lines, and the lines in
between that are less indented (the end of a string, say) are left alone. With soft wrap, the
line goes down the rows a line is wrapped onto too. Only the lines in view, and a screen
around them, are drawn; it is drawn again only when what it covers changes: the cursor's
block, the view past those lines, the indentation or the line breaks of the text (typing in a
line changes nothing drawn, and costs next to nothing). The braces are read a batch of lines
at a time and searched by Lua's patterns, so a long file without a syntax tree is quick too.
It uses `buffer:set_overlays`, `buffer:set_line_number_styles` and `buffer:get_indents`, which
any plugin can use.

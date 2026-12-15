pub(crate) mod dap;
pub(crate) mod dap_variables;
pub(crate) mod diff;
pub(crate) mod git;
pub(crate) mod git_history;
pub(crate) mod lsp;
pub(crate) mod merge;
pub(crate) mod notification;
pub(crate) mod quicklist;
pub(crate) mod snippets;
pub(crate) mod syntax;
pub(crate) mod todos;
pub(crate) mod url_buffer;
pub(crate) use diff::{
    diff_align_bottom, diff_align_top, diff_apply_left_to_right, diff_close, diff_commit,
    diff_next_change, diff_next_file, diff_previous_change, diff_previous_file, diff_snap,
    diff_stage,
};
pub(crate) use merge::{
    merge_close, merge_next_conflict, merge_previous_conflict, merge_snap, merge_take_both,
    merge_take_local, merge_take_remote,
};
pub(crate) mod typed;

pub use dap::*;
use futures_util::FutureExt;
use helix_event::status;
use helix_stdx::{
    path::{self, find_paths},
    rope::{self, RopeSliceExt},
};
use helix_vcs::Hunk;
use helix_view::document::LineBlameError;
pub use lsp::*;
pub use notification::*;
pub use syntax::*;
pub use todos::*;
use tui::{
    text::{Span, Spans},
    widgets::Cell,
};
pub use typed::*;

use helix_core::{
    case_conversion, char_idx_at_visual_offset,
    chars::char_is_word,
    command_line::{self, Args},
    comment,
    doc_formatter::TextFormat,
    encoding, find_workspace,
    graphemes::{
        self, next_folded_grapheme_boundary, next_grapheme_boundary, prev_folded_grapheme_boundary,
        prev_grapheme_boundary,
    },
    history::UndoKind,
    increment,
    indent::{self, IndentStyle},
    line_ending::{get_line_ending_of_str, line_end_char_index, rope_is_line_ending},
    match_brackets,
    movement::{self, move_vertically_visual, Direction},
    object, pos_at_coords,
    regex::{self, Regex},
    search::{self, GraphemeMatcher},
    selection,
    surround::{self, FindType},
    syntax::config::{BlockCommentToken, LanguageServerFeature},
    text_annotations::{Overlay, TextAnnotations},
    text_folding::{self, RopeSliceFoldExt},
    textobject,
    unicode::width::UnicodeWidthChar,
    visual_offset_from_block, Deletion, LineEnding, Position, Range, Rope, RopeReader, RopeSlice,
    Selection, SmallVec, Syntax, Tendril, Transaction,
};
use helix_view::{
    document::{FormatterError, Mode, SCRATCH_BUFFER_NAME},
    editor::{Action, Motion, ScrolloffConfig},
    expansion,
    icons::ICONS,
    info::Info,
    input::KeyEvent,
    keyboard::KeyCode,
    persistence,
    theme::Style,
    tree::{self, Dimension, Resize},
    view::{Jump, View},
    Document, DocumentId, Editor, ViewId,
};

use anyhow::{anyhow, bail, ensure, Context as _};
use insert::*;
use movement::Movement;

use crate::{
    compositor::{self, Component, Compositor},
    filter_picker_entry,
    job::Callback,
    ui::{self, overlay::overlaid, Picker, PickerColumn, Popup, Prompt, PromptEvent},
};

use crate::job::{self, Jobs};
use std::{cmp::Ordering, collections::HashSet, fmt, future::Future, io::Read, num::NonZeroUsize};

use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

use helix_stdx::Url;
use serde::de::{self, Deserialize, Deserializer};
use std::sync::LazyLock;

use grep_matcher::Matcher;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{sinks, BinaryDetection, SearcherBuilder};
use ignore::{DirEntry, WalkBuilder, WalkState};

use helix_plugin::PluginManager;

pub type OnKeyCallback = Box<dyn FnOnce(&mut Context, KeyEvent)>;
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum OnKeyCallbackKind {
    PseudoPending,
    Fallback,
}

pub struct Context<'a> {
    pub register: Option<char>,
    pub count: Option<NonZeroUsize>,
    pub editor: &'a mut Editor,

    pub callback: Vec<crate::compositor::Callback>,
    pub on_next_key_callback: Option<(OnKeyCallback, OnKeyCallbackKind)>,
    pub jobs: &'a mut Jobs,
    pub plugin_manager: Option<std::sync::Arc<PluginManager>>,
}

/// Runs plugin action `id` (a key a plugin added to the diff viewer, the explorer or the
/// quickfix panel) with `context`; an error is shown.
pub fn run_plugin_action(
    editor: &mut Editor,
    plugin_manager: Option<&PluginManager>,
    id: u64,
    context: helix_view::plugin_ui::ActionContext,
) {
    let Some(plugin) = editor
        .plugin_actions
        .get(id)
        .map(|action| action.plugin.clone())
    else {
        return;
    };
    let Some(plugin_manager) = plugin_manager else {
        return;
    };
    if let Err(err) = plugin_manager.run_action(editor, &plugin, id, &context) {
        editor.set_error(format!("{plugin}: {err}"));
    }
}

impl Context<'_> {
    /// Push a new component onto the compositor.
    pub fn push_layer(&mut self, component: Box<dyn Component>) {
        self.callback
            .push(Box::new(|compositor: &mut Compositor, _| {
                compositor.push(component)
            }));
    }

    /// Call `replace_or_push` on the Compositor
    pub fn replace_or_push_layer<T: Component>(&mut self, id: &'static str, component: T) {
        self.callback
            .push(Box::new(move |compositor: &mut Compositor, _| {
                compositor.replace_or_push(id, component);
            }));
    }

    #[inline]
    pub fn on_next_key(
        &mut self,
        on_next_key_callback: impl FnOnce(&mut Context, KeyEvent) + 'static,
    ) {
        self.on_next_key_callback = Some((
            Box::new(on_next_key_callback),
            OnKeyCallbackKind::PseudoPending,
        ));
    }

    #[inline]
    pub fn on_next_key_fallback(
        &mut self,
        on_next_key_callback: impl FnOnce(&mut Context, KeyEvent) + 'static,
    ) {
        self.on_next_key_callback =
            Some((Box::new(on_next_key_callback), OnKeyCallbackKind::Fallback));
    }

    #[inline]
    pub fn callback<T, F>(
        &mut self,
        call: impl Future<Output = helix_lsp::Result<T>> + 'static + Send,
        callback: F,
    ) where
        T: Send + 'static,
        F: FnOnce(&mut Editor, &mut Compositor, T) + Send + 'static,
    {
        self.jobs.callback(make_job_callback(call, callback));
    }

    /// Returns 1 if no explicit count was provided
    #[inline]
    pub fn count(&self) -> usize {
        self.count.map_or(1, |v| v.get())
    }

    /// Waits on all pending jobs, and then tries to flush all pending write
    /// operations for all documents.
    pub fn block_try_flush_writes(&mut self) -> anyhow::Result<()> {
        compositor::Context {
            editor: self.editor,
            jobs: self.jobs,
            scroll: None,
            plugin_manager: self.plugin_manager.clone(),
        }
        .block_try_flush_writes()
    }
}

#[inline]
fn make_job_callback<T, F>(
    call: impl Future<Output = helix_lsp::Result<T>> + 'static + Send,
    callback: F,
) -> std::pin::Pin<Box<impl Future<Output = Result<Callback, anyhow::Error>>>>
where
    T: Send + 'static,
    F: FnOnce(&mut Editor, &mut Compositor, T) + Send + 'static,
{
    Box::pin(async move {
        let response = call.await?;
        let call: job::Callback = Callback::EditorCompositor(Box::new(
            move |editor: &mut Editor, compositor: &mut Compositor| {
                callback(editor, compositor, response)
            },
        ));
        Ok(call)
    })
}

use helix_view::{align_view, Align};

/// MappableCommands are commands that can be bound to keys, executable in
/// normal, insert or select mode.
///
/// There are three kinds:
///
/// * Static: commands usually bound to keys and used for editing, movement,
///   etc., for example `move_char_left`.
/// * Typable: commands executable from command mode, prefixed with a `:`,
///   for example `:write!`.
/// * Macro: a sequence of keys to execute, for example `@miw`.
#[derive(Clone)]
pub enum MappableCommand {
    Typable {
        name: String,
        args: String,
        doc: String,
    },
    Static {
        name: &'static str,
        fun: fn(cx: &mut Context),
        doc: &'static str,
    },
    Macro {
        name: String,
        keys: Vec<KeyEvent>,
    },
}

macro_rules! static_commands {
    ( $($name:ident, $doc:literal,)* ) => {
        $(
            #[allow(non_upper_case_globals)]
            pub const $name: Self = Self::Static {
                name: stringify!($name),
                fun: $name,
                doc: $doc
            };
        )*

        pub const STATIC_COMMAND_LIST: &'static [Self] = &[
            $( Self::$name, )*
        ];
    }
}

/// The names of the typable commands (`write`, `buffer-close`...), without their aliases.
pub fn typable_command_names() -> impl Iterator<Item = &'static str> {
    typed::TYPABLE_COMMAND_LIST
        .iter()
        .map(|command| command.name)
}

impl MappableCommand {
    pub fn execute(&self, cx: &mut Context) {
        match &self {
            Self::Typable { name, args, doc: _ } => {
                // a custom command (which may shadow a built-in one)
                let custom = cx.editor.config().commands.get(name.as_str()).cloned();
                if let Some(custom) = custom {
                    // the register selected (`"a`) is seen by the commands it runs
                    cx.editor.selected_register = cx.register;
                    let mut compositor_cx = compositor::Context {
                        editor: cx.editor,
                        jobs: cx.jobs,
                        scroll: None,
                        plugin_manager: cx.plugin_manager.clone(),
                    };
                    let res = typed::run_custom_command(
                        &mut compositor_cx,
                        name,
                        &custom,
                        args,
                        PromptEvent::Validate,
                    );
                    compositor_cx.editor.selected_register = None;
                    if let Err(e) = res {
                        compositor_cx.editor.set_error(format!("{}", e));
                    }
                    // what the commands asked of the compositor
                    for callback in std::mem::take(&mut cx.callback) {
                        compositor::defer(callback);
                    }
                } else if let Some(command) = typed::TYPABLE_COMMAND_MAP.get(name.as_str()) {
                    // Set the register early so it can be seen by the typable command
                    cx.editor.selected_register = cx.register;
                    let mut cx = compositor::Context {
                        editor: cx.editor,
                        jobs: cx.jobs,
                        scroll: None,
                        plugin_manager: cx.plugin_manager.clone(),
                    };
                    let res = typed::execute_command(&mut cx, command, args, PromptEvent::Validate);
                    cx.editor.selected_register = None;
                    if let Err(e) = res {
                        cx.editor.set_error(format!("{}", e));
                    }
                } else if let Some(plugin_manager) = &cx.plugin_manager {
                    let args: Vec<String> =
                        args.split_whitespace().map(|s| s.to_string()).collect();
                    if let Err(e) = plugin_manager.execute_command(cx.editor, name, args) {
                        cx.editor.set_error(format!("{}", e));
                    }
                } else {
                    cx.editor.set_error(format!("no such command: '{name}'"));
                }
            }
            Self::Static { fun, .. } => (fun)(cx),
            Self::Macro { keys, .. } => {
                // Protect against recursive macros.
                if cx.editor.macro_replaying.contains(&'@') {
                    cx.editor.set_error(
                        "Cannot execute macro because the [@] register is already playing a macro",
                    );
                    return;
                }
                cx.editor.macro_replaying.push('@');
                let keys = keys.clone();
                cx.callback.push(Box::new(move |compositor, cx| {
                    for key in keys.into_iter() {
                        compositor.handle_event(&compositor::Event::Key(key), cx);
                    }
                    cx.editor.macro_replaying.pop();
                }));
            }
        }
    }

    pub fn name(&self) -> &str {
        match &self {
            Self::Typable { name, .. } => name,
            Self::Static { name, .. } => name,
            Self::Macro { name, .. } => name,
        }
    }

    pub fn doc(&self) -> &str {
        match &self {
            Self::Typable { doc, .. } => doc,
            Self::Static { doc, .. } => doc,
            Self::Macro { name, .. } => name,
        }
    }

    #[rustfmt::skip]
    static_commands!(
        no_op, "Do nothing",
        move_char_left, "Move left",
        move_char_right, "Move right",
        move_line_up, "Move up",
        move_line_down, "Move down",
        move_visual_line_up, "Move up",
        move_visual_line_down, "Move down",
        extend_char_left, "Extend left",
        extend_char_right, "Extend right",
        extend_line_up, "Extend up",
        extend_line_down, "Extend down",
        extend_visual_line_up, "Extend up",
        extend_visual_line_down, "Extend down",
        copy_selection_on_next_line, "Copy selection on next line",
        copy_selection_on_prev_line, "Copy selection on previous line",
        move_next_word_start, "Move to start of next word",
        move_prev_word_start, "Move to start of previous word",
        move_next_word_end, "Move to end of next word",
        move_prev_word_end, "Move to end of previous word",
        move_next_long_word_start, "Move to start of next long word",
        move_prev_long_word_start, "Move to start of previous long word",
        move_next_long_word_end, "Move to end of next long word",
        move_prev_long_word_end, "Move to end of previous long word",
        move_next_sub_word_start, "Move to start of next sub word",
        move_prev_sub_word_start, "Move to start of previous sub word",
        move_next_sub_word_end, "Move to end of next sub word",
        move_prev_sub_word_end, "Move to end of previous sub word",
        move_parent_node_end, "Move to end of the parent node",
        move_parent_node_start, "Move to beginning of the parent node",
        extend_next_word_start, "Extend to start of next word",
        extend_prev_word_start, "Extend to start of previous word",
        extend_next_word_end, "Extend to end of next word",
        extend_prev_word_end, "Extend to end of previous word",
        extend_next_long_word_start, "Extend to start of next long word",
        extend_prev_long_word_start, "Extend to start of previous long word",
        extend_next_long_word_end, "Extend to end of next long word",
        extend_prev_long_word_end, "Extend to end of prev long word",
        extend_next_sub_word_start, "Extend to start of next sub word",
        extend_prev_sub_word_start, "Extend to start of previous sub word",
        extend_next_sub_word_end, "Extend to end of next sub word",
        extend_prev_sub_word_end, "Extend to end of prev sub word",
        extend_parent_node_end, "Extend to end of the parent node",
        extend_parent_node_start, "Extend to beginning of the parent node",
        find_till_char, "Move till next occurrence of char",
        find_next_char, "Move to next occurrence of char",
        extend_till_char, "Extend till next occurrence of char",
        extend_next_char, "Extend to next occurrence of char",
        till_prev_char, "Move till previous occurrence of char",
        find_prev_char, "Move to previous occurrence of char",
        extend_till_prev_char, "Extend till previous occurrence of char",
        extend_prev_char, "Extend to previous occurrence of char",
        repeat_last_motion, "Repeat last motion",
        repeat_last_insert, "Repeat last insert",
        replace, "Replace with new char",
        switch_to_alternate_case, "Switch to aLTERNATE cASE",
        switch_to_uppercase, "Switch to UPPERCASE",
        switch_to_lowercase, "Switch to lowercase",
        switch_to_pascal_case, "Switch to PascalCase",
        switch_to_camel_case, "Switch to camelCase",
        switch_to_title_case, "Switch to Title Case",
        switch_to_sentence_case, "Switch to Sentence case",
        switch_to_snake_case, "Switch to snake_case",
        switch_to_kebab_case, "Switch to kebab-case",
        page_up, "Move page up",
        page_down, "Move page down",
        half_page_up, "Move half page up",
        half_page_down, "Move half page down",
        page_cursor_up, "Move page and cursor up",
        page_cursor_down, "Move page and cursor down",
        page_cursor_half_up, "Move page and cursor half up",
        page_cursor_half_down, "Move page and cursor half down",
        select_all, "Select whole document",
        select_regex, "Select all regex matches inside selections",
        select_all_textobjects_around, "Select all textobjects around selections",
        select_all_textobjects_inner, "Select all textobjects inside selections",
        split_selection, "Split selections on regex matches",
        split_selection_on_newline, "Split selection on newlines",
        merge_selections, "Merge selections",
        merge_consecutive_selections, "Merge consecutive selections",
        search, "Search for regex pattern",
        rsearch, "Reverse search for regex pattern",
        search_next, "Select next search match",
        search_prev, "Select previous search match",
        extend_search_next, "Add next search match to selection",
        extend_search_prev, "Add previous search match to selection",
        search_selection, "Use current selection as search pattern",
        search_selection_detect_word_boundaries, "Use current selection as the search pattern, automatically wrapping with `\\b` on word boundaries",
        make_search_word_bounded, "Modify current search to make it word bounded",
        global_search, "Global search in workspace folder",
        local_search_grep, "Local search in buffer",
        local_search_fuzzy, "Fuzzy local search in buffer",
        extend_line, "Select current line, if already selected, extend to another line based on the anchor",
        extend_line_below, "Select current line, if already selected, extend to next line",
        extend_line_above, "Select current line, if already selected, extend to previous line",
        select_line_above, "Select current line, if already selected, extend or shrink line above based on the anchor",
        select_line_below, "Select current line, if already selected, extend or shrink line below based on the anchor",
        extend_to_line_bounds, "Extend selection to line bounds",
        shrink_to_line_bounds, "Shrink selection to line bounds",
        delete_selection, "Delete selection",
        delete_selection_noyank, "Delete selection without yanking",
        change_selection, "Change selection",
        change_selection_noyank, "Change selection without yanking",
        collapse_selection, "Collapse selection into single cursor",
        flip_selections, "Flip selection cursor and anchor",
        ensure_selections_forward, "Ensure all selections face forward",
        insert_mode, "Insert before selection",
        append_mode, "Append after selection",
        command_mode, "Enter command mode",
        file_picker, "Open file picker",
        recent_picker, "Open recent file picker",
        file_picker_in_current_buffer_directory, "Open file picker at current buffer's directory",
        file_picker_in_current_directory, "Open file picker at current working directory",
        file_explorer, "Open file explorer in workspace root",
        file_explorer_in_current_buffer_directory, "Open file explorer at current buffer's directory",
        file_explorer_in_current_directory, "Open file explorer at current working directory",
        diff_next_change, "Go to the next change of a side-by-side diff (the other side follows)",
        diff_stage, "Stage the change under the cursor of a side-by-side diff against git, or unstage it",
        diff_commit, "Commit what is staged: write the message (:w commits)",
        merge_next_conflict, "Go to the next conflict of the merge conflict resolver",
        merge_previous_conflict, "Go to the previous conflict of the merge conflict resolver",
        merge_take_local, "Resolve the conflict under the cursor with your side (local, ours)",
        merge_take_remote, "Resolve the conflict under the cursor with their side (remote, theirs)",
        merge_take_both, "Resolve the conflict under the cursor with both sides: yours, then theirs",
        merge_snap, "Line the other windows of the merge up with the cursor's line",
        merge_close, "Close the merge conflict resolver (the result stays)",
        diff_next_file, "Show the next changed file of a review in its side-by-side diff",
        diff_previous_file, "Show the previous changed file of a review in its side-by-side diff",
        diff_previous_change, "Go to the previous change of a side-by-side diff (the other side follows)",
        diff_snap, "Line the other side of a diff up with the cursor's line",
        diff_align_top, "Both sides of a diff to their first line",
        diff_align_bottom, "Both sides of a diff to their last line",
        diff_apply_left_to_right, "Replace the change under the cursor on the right side of a diff with the left side's lines",
        diff_close, "Close the side-by-side diff (the right side's buffer stays)",
        explorer, "Show the explorer on the side set by [editor.explorer] side (left, right or floating), or hide it when it is open",
        explorer_focus, "Focus the explorer file tree panel (opening it if hidden)",
        explorer_blur, "Move keyboard focus from the explorer file tree to the buffer area",
        explorer_float, "Show the explorer as a floating window, or hide it when it is one",
        explorer_refresh, "Refresh the explorer panel from disk",
        explorer_reveal, "Reveal the current file in the explorer panel",
        explorer_open, "In the explorer: expand the directory under the cursor, or open the file",
        explorer_open_vsplit, "In the explorer: open the file under the cursor in a vertical split",
        explorer_open_hsplit, "In the explorer: open the file under the cursor in a horizontal split",
        explorer_collapse, "In the explorer: collapse the directory under the cursor, or go to its parent",
        explorer_parent_folder, "In the explorer: move the cursor to the parent directory's row",
        explorer_first_row, "In the explorer: jump to the first row",
        explorer_last_row, "In the explorer: jump to the last row",
        explorer_filter, "In the explorer: type in the filter box",
        explorer_toggle_hidden, "In the explorer: show or hide hidden files",
        explorer_create, "In the explorer: create a file (a directory when the name ends in /) in the selected directory",
        explorer_create_folder, "In the explorer: create a directory in the selected directory",
        explorer_rename, "In the explorer: rename the entry under the cursor, or the marked entries",
        explorer_delete, "In the explorer: delete the entry under the cursor, or the marked entries",
        explorer_cut, "In the explorer: cut the entry under the cursor, or the marked entries, to move them with explorer_paste",
        explorer_copy, "In the explorer: copy the entry under the cursor, or the marked entries",
        explorer_paste, "In the explorer: paste what was cut or copied into the directory under the cursor",
        explorer_toggle_mark, "In the explorer: mark the entry under the cursor (or unmark it) and move down",
        explorer_mark_range, "In the explorer: mark every entry from the last one marked to the cursor",
        explorer_unmark_all, "In the explorer: unmark everything",
        explorer_close, "Close the explorer",
        explorer_leave, "In the explorer: unmark everything, else clear the filter, else hand the keyboard back to the editor",
        code_action, "Perform code action",
        code_lens, "Run a code lens (run, test, ...) of the current line",
        code_lens_picker, "Pick a code lens of the file to run",
        code_action_picker, "Perform code action in a picker",
        buffer_picker, "Open buffer picker",
        jumplist_picker, "Open jumplist picker",
        symbol_picker, "Open symbol picker",
        syntax_symbol_picker, "Open symbol picker from syntax information",
        lsp_or_syntax_symbol_picker, "Open symbol picker from LSP or syntax information",
        changed_file_picker, "Open changed file picker",
        git_stash_picker, "Open git stash picker",
        git_file_history, "Browse commits that changed the current file",
        git_history, "Browse repository commits and the files they changed",
        select_references_to_symbol_under_cursor, "Select symbol references",
        workspace_symbol_picker, "Open workspace symbol picker",
        syntax_workspace_symbol_picker, "Open workspace symbol picker from syntax information",
        lsp_or_syntax_workspace_symbol_picker, "Open workspace symbol picker from LSP or syntax information",
        diagnostics_picker, "Open diagnostic picker",
        workspace_diagnostics_picker, "Open workspace diagnostic picker",
        todos_picker, "Show task tags (TODO, FIXME, ...) of the current file",
        workspace_todos_picker, "Show task tags (TODO, FIXME, ...) of the workspace",
        last_picker, "Open last picker",
        insert_at_line_start, "Insert at start of line",
        insert_at_line_end, "Insert at end of line",
        open_below, "Open new line below selection",
        open_above, "Open new line above selection",
        normal_mode, "Enter normal mode",
        select_mode, "Enter selection extend mode",
        exit_select_mode, "Exit selection mode",
        goto_definition, "Goto definition",
        goto_declaration, "Goto declaration",
        add_newline_above, "Add newline above",
        add_newline_below, "Add newline below",
        move_lines_up, "Move current line selection up",
        move_lines_down, "Move current line selection down",
        goto_type_definition, "Goto type definition",
        goto_implementation, "Goto implementation",
        goto_file_start, "Goto line number <n> else file start",
        goto_file_end, "Goto file end",
        extend_to_file_start, "Extend to line number<n> else file start",
        extend_to_file_end, "Extend to file end",
        goto_file, "Goto files/URLs in selections",
        goto_file_hsplit, "Goto files in selections (hsplit)",
        goto_file_vsplit, "Goto files in selections (vsplit)",
        goto_reference, "Goto references",
        goto_window_top, "Goto window top",
        goto_window_center, "Goto window center",
        goto_window_bottom, "Goto window bottom",
        goto_last_accessed_file, "Goto last accessed file",
        goto_last_modified_file, "Goto last modified file",
        goto_last_modification, "Goto last modification",
        goto_older_change, "Goto older change (changelist)",
        goto_newer_change, "Goto newer change (changelist)",
        save_selections, "Save selections (in register ^ or the one picked)",
        restore_selections, "Restore saved selections",
        add_saved_selections, "Add saved selections to the selections",
        goto_line, "Goto line",
        goto_last_line, "Goto last line",
        extend_to_last_line, "Extend to last line",
        goto_first_diag, "Goto first diagnostic",
        goto_last_diag, "Goto last diagnostic",
        goto_next_diag, "Goto next diagnostic",
        goto_prev_diag, "Goto previous diagnostic",
        goto_next_change, "Goto next change",
        goto_prev_change, "Goto previous change",
        goto_first_change, "Goto first change",
        goto_last_change, "Goto last change",
        grow_buffer_width, "Grow focused container width",
        shrink_buffer_width, "Shrink focused container width",
        grow_buffer_height, "Grow focused container height",
        shrink_buffer_height, "Shrink focused container height",
        toggle_focus_window, "Toggle focus mode on buffer",
        goto_line_start, "Goto line start",
        goto_line_end, "Goto line end",
        goto_column, "Goto column",
        extend_to_column, "Extend to column",
        goto_next_buffer, "Goto next buffer",
        goto_previous_buffer, "Goto previous buffer",
        goto_line_end_newline, "Goto newline at line end",
        goto_first_nonwhitespace, "Goto first non-blank in line",
        trim_selections, "Trim whitespace from selections",
        extend_to_line_start, "Extend to line start",
        extend_to_first_nonwhitespace, "Extend to first non-blank in line",
        extend_to_line_end, "Extend to line end",
        extend_to_line_end_newline, "Extend to line end",
        signature_help, "Show signature help",
        inline_completion_accept, "Accept the inline completion",
        inline_completion_dismiss, "Dismiss the inline completion",
        inline_completion_trigger, "Request an inline completion",
        inline_completion_next, "Show the next inline completion",
        inline_completion_prev, "Show the previous inline completion",
        smart_tab, "Insert tab if all cursors have all whitespace to their left; otherwise, run a separate command.",
        insert_tab, "Insert tab char",
        insert_newline, "Insert newline char",
        insert_char_interactive, "Insert an interactively-chosen char",
        append_char_interactive, "Append an interactively-chosen char",
        delete_char_backward, "Delete previous char",
        delete_char_forward, "Delete next char",
        delete_word_backward, "Delete previous word",
        delete_word_forward, "Delete next word",
        kill_to_line_start, "Delete till start of line",
        kill_to_line_end, "Delete till end of line",
        undo, "Undo change",
        redo, "Redo change",
        earlier, "Move backward in history",
        later, "Move forward in history",
        commit_undo_checkpoint, "Commit changes to new checkpoint",
        yank, "Yank selection",
        yank_to_clipboard, "Yank selections to clipboard",
        yank_to_primary_clipboard, "Yank selections to primary clipboard",
        yank_joined, "Join and yank selections",
        yank_joined_to_clipboard, "Join and yank selections to clipboard",
        yank_main_selection_to_clipboard, "Yank main selection to clipboard",
        yank_joined_to_primary_clipboard, "Join and yank selections to primary clipboard",
        yank_main_selection_to_primary_clipboard, "Yank main selection to primary clipboard",
        replace_with_yanked, "Replace with yanked text",
        replace_selections_with_text, "Replace selections with typed text (repeat with .)",
        replace_selections_with_clipboard, "Replace selections by clipboard content",
        replace_selections_with_primary_clipboard, "Replace selections by primary clipboard",
        paste_after, "Paste after selection",
        paste_before, "Paste before selection",
        paste_clipboard_after, "Paste clipboard after selections",
        paste_clipboard_before, "Paste clipboard before selections",
        paste_primary_clipboard_after, "Paste primary clipboard after selections",
        paste_primary_clipboard_before, "Paste primary clipboard before selections",
        indent, "Indent selection",
        unindent, "Unindent selection",
        format_selections, "Format selection",
        join_selections, "Join lines inside selection",
        join_selections_space, "Join lines inside selection and select spaces",
        keep_selections, "Keep selections matching regex",
        remove_selections, "Remove selections matching regex",
        align_selections, "Align selections in column",
        keep_primary_selection, "Keep primary selection",
        remove_primary_selection, "Remove primary selection",
        completion, "Invoke completion popup",
        hover, "Show docs for item under cursor",
        goto_hover, "Show docs for item under cursor in a new buffer",
        toggle_comments, "Comment/uncomment selections",
        toggle_line_comments, "Line comment/uncomment selections",
        toggle_block_comments, "Block comment/uncomment selections",
        rotate_selections_forward, "Rotate selections forward",
        rotate_selections_backward, "Rotate selections backward",
        rotate_selection_contents_forward, "Rotate selection contents forward",
        rotate_selection_contents_backward, "Rotate selections contents backward",
        reverse_selection_contents, "Reverse selections contents",
        expand_selection, "Expand selection to parent syntax node",
        shrink_selection, "Shrink selection to previously expanded syntax node",
        select_next_sibling, "Select next sibling in the syntax tree",
        select_prev_sibling, "Select previous sibling the in syntax tree",
        select_all_siblings, "Select all siblings of the current node",
        select_all_children, "Select all children of the current node",
        jump_forward, "Jump forward on jumplist",
        jump_backward, "Jump backward on jumplist",
        save_selection, "Save current selection to jumplist",
        jump_view_right, "Jump to right split",
        jump_view_left, "Jump to left split",
        jump_view_up, "Jump to split above",
        jump_view_down, "Jump to split below",
        swap_view_right, "Swap with right split",
        swap_view_left, "Swap with left split",
        swap_view_up, "Swap with split above",
        swap_view_down, "Swap with split below",
        transpose_view, "Transpose splits",
        rotate_view, "Goto next window",
        rotate_view_reverse, "Goto previous window",
        hsplit, "Horizontal bottom split",
        hsplit_new, "Horizontal bottom split scratch buffer",
        vsplit, "Vertical right split",
        vsplit_new, "Vertical right split scratch buffer",
        wclose, "Close window",
        wonly, "Close windows except current",
        tab_new, "Open the current buffer in a new tab page",
        tab_close, "Close the tab page (its windows)",
        tab_next, "Show the next tab page",
        tab_previous, "Show the previous tab page",
        select_register, "Select register",
        insert_register, "Insert register",
        copy_between_registers, "Copy between two registers",
        align_view_middle, "Align view middle",
        align_view_top, "Align view top",
        align_view_center, "Align view center",
        align_view_bottom, "Align view bottom",
        scroll_up, "Scroll view up",
        scroll_down, "Scroll view down",
        match_brackets, "Goto matching bracket",
        surround_add, "Surround add",
        surround_replace, "Surround replace",
        surround_delete, "Surround delete",
        select_textobject_inside_type, "Select inside type definition (tree-sitter)",
        select_textobject_around_type, "Select around type definition (tree-sitter)",
        select_textobject_inside_function, "Select inside function (tree-sitter)",
        select_textobject_around_function, "Select around function (tree-sitter)",
        select_textobject_inside_parameter, "Select inside argument/parameter (tree-sitter)",
        select_textobject_around_parameter, "Select around argument/parameter (tree-sitter)",
        select_textobject_inside_comment, "Select inside comment (tree-sitter)",
        select_textobject_around_comment, "Select around comment (tree-sitter)",
        select_textobject_inside_test, "Select inside test (tree-sitter)",
        select_textobject_around_test, "Select around test (tree-sitter)",
        select_textobject_inside_indentation, "Select inside indentation block",
        select_textobject_around_indentation, "Select around indentation block",
        select_textobject_inside_entry, "Select inside data structure entry (tree-sitter)",
        select_textobject_around_entry, "Select around data structure entry (tree-sitter)",
        select_textobject_inside_xml_element, "Select inside (X)HTML element (tree-sitter)",
        select_textobject_around_xml_element, "Select around (X)HTML element (tree-sitter)",
        select_textobject_inside_paragraph, "Select inside paragraph",
        select_textobject_around_paragraph, "Select around paragraph",
        select_textobject_inside_closest_surrounding_pair, "Select inside closest surrounding pair (tree-sitter)",
        select_textobject_around_closest_surrounding_pair, "Select around closest surrounding pair (tree-sitter)",
        select_textobject_inside_word, "Select inside word",
        select_textobject_around_word, "Select around word",
        select_textobject_inside_WORD, "Select inside WORD",
        select_textobject_around_WORD, "Select around WORD",
        select_textobject_inside_change, "Select inside VCS change",
        select_textobject_around_change, "Select around VCS change",
        goto_next_function, "Goto next function",
        goto_prev_function, "Goto previous function",
        goto_next_class, "Goto next type definition",
        goto_prev_class, "Goto previous type definition",
        goto_next_parameter, "Goto next parameter",
        goto_prev_parameter, "Goto previous parameter",
        goto_next_comment, "Goto next comment",
        goto_prev_comment, "Goto previous comment",
        goto_next_test, "Goto next test",
        goto_prev_test, "Goto previous test",
        goto_next_xml_element, "Goto next (X)HTML element",
        goto_prev_xml_element, "Goto previous (X)HTML element",
        goto_next_entry, "Goto next pairing",
        goto_prev_entry, "Goto previous pairing",
        goto_next_paragraph, "Goto next paragraph",
        goto_prev_paragraph, "Goto previous paragraph",
        dap_launch, "Launch debug target",
        dap_restart, "Restart debugging session",
        dap_toggle_breakpoints, "Toggle breakpoints",
        dap_continue, "Continue program execution",
        dap_pause, "Pause program execution",
        dap_step_in, "Step in",
        dap_step_out, "Step out",
        dap_next, "Step to next",
        dap_variables, "List variables",
        dap_terminate, "End debug session",
        dap_edit_condition, "Edit breakpoint condition on current line",
        dap_edit_log, "Edit breakpoint log message on current line",
        dap_switch_thread, "Switch current thread",
        dap_switch_stack_frame, "Switch stack frame",
        dap_switch_session, "Switch debug session",
        dap_enable_exceptions, "Enable exception breakpoints",
        dap_disable_exceptions, "Disable exception breakpoints",
        shell_pipe, "Pipe selections through shell command",
        shell_pipe_to, "Pipe selections into shell command ignoring output",
        shell_insert_output, "Insert shell command output before selections",
        shell_append_output, "Append shell command output after selections",
        shell_keep_pipe, "Filter selections with shell predicate",
        suspend, "Suspend and return to shell",
        rename_symbol, "Rename symbol",
        increment, "Increment item under cursor",
        decrement, "Decrement item under cursor",
        record_macro, "Record macro",
        replay_macro, "Replay macro",
        command_palette, "Open command palette",
        goto_word, "Jump to a two-character label",
        extend_to_word, "Extend to a two-character label",
        goto_next_tabstop, "Goto next snippet placeholder",
        goto_prev_tabstop, "Goto next snippet placeholder",
        blame_line, "Show blame for the current line",
        blame_details, "Show commit details for the current line in a popup",
        snippet_picker, "Open the snippet picker",
        add_to_quicklist, "Add the current location to the quicklist",
        quicklist_next, "Go to the next quicklist entry",
        quicklist_prev, "Go to the previous quicklist entry",
        quicklist_next_in_file, "Go to the next quicklist entry in this file",
        quicklist_prev_in_file, "Go to the previous quicklist entry in this file",
        quicklist_picker, "Open the quicklist picker",
        add_to_location_list, "Add the current location to the location list of the window",
        location_list_next, "Go to the next entry of the window's location list",
        location_list_prev, "Go to the previous entry of the window's location list",
        location_list_picker, "Open the location list of the window (like :lopen)",
        undo_tree, "Show the undo tree: every revision of the buffer, branches included",
        quickfix, "Show the quickfix panel with the focus (the last list it showed, or the quicklist), or hide it when it is open",
        quickfix_focus, "Focus the quickfix panel (shows the quicklist in it when it is closed, like :copen)",
        restore_change, "Restore the changes touched by the selections from the diff base (HEAD)",
        rotate_selections_first, "Make the first selection your primary one",
        rotate_selections_last, "Make the last selection your primary one",
        fold, "Fold the text object under the cursor (else the language server's folding range, else the indented block)",
        unfold, "Open the folds at the cursor's line",
        unfold_recursive, "Open the folds at the cursor's line and the folds inside them",
        toggle_fold, "Open the fold at the cursor's line, or fold there",
        fold_all, "Fold every text object of the document (else every folding range, else every indented block)",
        unfold_all, "Unfold everything",
        fold_indent, "Fold the block of more indented lines the cursor is in",
    );
}

impl fmt::Debug for MappableCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MappableCommand::Static { name, .. } => {
                f.debug_tuple("MappableCommand").field(name).finish()
            }
            MappableCommand::Typable { name, args, .. } => f
                .debug_tuple("MappableCommand")
                .field(name)
                .field(args)
                .finish(),
            MappableCommand::Macro { name, keys, .. } => f
                .debug_tuple("MappableCommand")
                .field(name)
                .field(keys)
                .finish(),
        }
    }
}

impl fmt::Display for MappableCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl std::str::FromStr for MappableCommand {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Some(suffix) = s.strip_prefix(':') {
            let (name, args, _) = command_line::split(suffix);
            ensure!(!name.is_empty(), "Expected typable command name");
            let cmd = typed::TYPABLE_COMMAND_MAP.get(name);

            let doc = if let Some(cmd) = cmd {
                if args.is_empty() {
                    cmd.doc.to_string()
                } else {
                    format!(":{} {:?}", cmd.name, args)
                }
            } else {
                format!(":{} {:?}", name, args)
            };

            Ok(MappableCommand::Typable {
                name: name.to_owned(),
                doc,
                args: args.to_string(),
            })
        } else if let Some(suffix) = s.strip_prefix('@') {
            helix_view::input::parse_macro(suffix).map(|keys| Self::Macro {
                name: s.to_string(),
                keys,
            })
        } else {
            MappableCommand::STATIC_COMMAND_LIST
                .iter()
                .find(|cmd| cmd.name() == s)
                .cloned()
                .ok_or_else(|| anyhow!("No command named '{}'", s))
        }
    }
}

impl<'de> Deserialize<'de> for MappableCommand {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(de::Error::custom)
    }
}

impl PartialEq for MappableCommand {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                MappableCommand::Typable {
                    name: first_name,
                    args: first_args,
                    ..
                },
                MappableCommand::Typable {
                    name: second_name,
                    args: second_args,
                    ..
                },
            ) => first_name == second_name && first_args == second_args,
            (
                MappableCommand::Static {
                    name: first_name, ..
                },
                MappableCommand::Static {
                    name: second_name, ..
                },
            ) => first_name == second_name,
            _ => false,
        }
    }
}

// TODO: this is mostly a copy of MappableCommand. Fold this into MappableCommand?
#[derive(Debug, Clone)]
pub struct FallbackCommand {
    name: &'static str,
    fun: fn(cx: &mut Context, ch: char),
    doc: &'static str,
}

impl PartialEq for FallbackCommand {
    fn eq(&self, other: &Self) -> bool {
        // Ignore `fun` as function pointer comparisons do not produce meaningful results.
        // See <https://doc.rust-lang.org/nightly/core/ptr/fn.fn_addr_eq.html>
        self.name == other.name && self.doc == other.doc
    }
}

impl Eq for FallbackCommand {}

macro_rules! static_fallback_commands {
    ( $($name:ident, $doc:literal,)* ) => {
        $(
            #[allow(non_upper_case_globals)]
            pub const $name: Self = Self {
                name: stringify!($name),
                fun: $name,
                doc: $doc
            };
        )*

        pub const FALLBACK_COMMAND_LIST: &'static [Self] = &[
            $( Self::$name, )*
        ];
    }
}

impl FallbackCommand {
    pub fn execute(&self, cx: &mut Context, ch: char) {
        (self.fun)(cx, ch)
    }

    pub fn doc(&self) -> &str {
        self.doc
    }

    #[rustfmt::skip]
    static_fallback_commands!(
        select_textobject_inside_surrounding_pair, "Select inside any character pair",
        select_textobject_around_surrounding_pair, "Select around any character pair",
        select_textobject_inside_prev_pair, "Select inside previous character pair",
        select_textobject_inside_next_pair, "Select inside next character pair",
    );
}

fn no_op(_cx: &mut Context) {}

type MoveFn =
    fn(RopeSlice, Range, Direction, usize, Movement, &TextFormat, &mut TextAnnotations) -> Range;

fn move_impl(cx: &mut Context, move_fn: MoveFn, dir: Direction, behaviour: Movement) {
    let count = cx.count();
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let text_fmt = doc.text_format(view.inner_area(doc).width, None);
    let mut annotations = view.text_annotations(doc, None);

    let selection = doc.selection(view.id).clone().transform(|range| {
        move_fn(
            text,
            range,
            dir,
            count,
            behaviour,
            &text_fmt,
            &mut annotations,
        )
    });
    drop(annotations);
    doc.set_selection(view.id, selection);
}

use helix_core::movement::{move_horizontally, move_vertically};

fn move_char_left(cx: &mut Context) {
    move_impl(cx, move_horizontally, Direction::Backward, Movement::Move)
}

fn move_char_right(cx: &mut Context) {
    move_impl(cx, move_horizontally, Direction::Forward, Movement::Move)
}

fn move_line_up(cx: &mut Context) {
    move_impl(cx, move_vertically, Direction::Backward, Movement::Move)
}

fn move_line_down(cx: &mut Context) {
    move_impl(cx, move_vertically, Direction::Forward, Movement::Move)
}

fn move_visual_line_up(cx: &mut Context) {
    move_impl(
        cx,
        move_vertically_visual,
        Direction::Backward,
        Movement::Move,
    )
}

fn move_visual_line_down(cx: &mut Context) {
    move_impl(
        cx,
        move_vertically_visual,
        Direction::Forward,
        Movement::Move,
    )
}

fn extend_char_left(cx: &mut Context) {
    move_impl(cx, move_horizontally, Direction::Backward, Movement::Extend)
}

fn extend_char_right(cx: &mut Context) {
    move_impl(cx, move_horizontally, Direction::Forward, Movement::Extend)
}

fn extend_line_up(cx: &mut Context) {
    move_impl(cx, move_vertically, Direction::Backward, Movement::Extend)
}

fn extend_line_down(cx: &mut Context) {
    move_impl(cx, move_vertically, Direction::Forward, Movement::Extend)
}

fn extend_visual_line_up(cx: &mut Context) {
    move_impl(
        cx,
        move_vertically_visual,
        Direction::Backward,
        Movement::Extend,
    )
}

fn extend_visual_line_down(cx: &mut Context) {
    move_impl(
        cx,
        move_vertically_visual,
        Direction::Forward,
        Movement::Extend,
    )
}

fn goto_line_end_impl(view: &mut View, doc: &mut Document, movement: Movement) {
    let text = doc.text().slice(..);

    let selection = doc.selection(view.id).clone().transform(|range| {
        let line = range.cursor_line(text);
        let line_start = text.line_to_char(line);

        let pos = graphemes::prev_grapheme_boundary(text, line_end_char_index(&text, line))
            .max(line_start);

        range.put_cursor(text, pos, movement == Movement::Extend)
    });
    doc.set_selection(view.id, selection);
}

fn goto_line_end(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    goto_line_end_impl(
        view,
        doc,
        if cx.editor.mode == Mode::Select {
            Movement::Extend
        } else {
            Movement::Move
        },
    )
}

fn extend_to_line_end(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    goto_line_end_impl(view, doc, Movement::Extend)
}

fn goto_line_end_newline_impl(view: &mut View, doc: &mut Document, movement: Movement) {
    let text = doc.text().slice(..);

    let selection = doc.selection(view.id).clone().transform(|range| {
        let line = range.cursor_line(text);
        let pos = line_end_char_index(&text, line);

        range.put_cursor(text, pos, movement == Movement::Extend)
    });
    doc.set_selection(view.id, selection);
}

fn goto_line_end_newline(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    goto_line_end_newline_impl(
        view,
        doc,
        if cx.editor.mode == Mode::Select {
            Movement::Extend
        } else {
            Movement::Move
        },
    )
}

fn extend_to_line_end_newline(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    goto_line_end_newline_impl(view, doc, Movement::Extend)
}

fn goto_line_start_impl(view: &mut View, doc: &mut Document, movement: Movement) {
    let text = doc.text().slice(..);

    let selection = doc.selection(view.id).clone().transform(|range| {
        let line = range.cursor_line(text);

        // adjust to start of the line
        let pos = text.line_to_char(line);
        range.put_cursor(text, pos, movement == Movement::Extend)
    });
    doc.set_selection(view.id, selection);
}

fn goto_line_start(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    goto_line_start_impl(
        view,
        doc,
        if cx.editor.mode == Mode::Select {
            Movement::Extend
        } else {
            Movement::Move
        },
    )
}

fn grow_buffer_width(cx: &mut Context) {
    cx.editor.resize_buffer(Resize::Grow, Dimension::Width);
}

fn shrink_buffer_width(cx: &mut Context) {
    cx.editor.resize_buffer(Resize::Shrink, Dimension::Width);
}
fn grow_buffer_height(cx: &mut Context) {
    cx.editor.resize_buffer(Resize::Grow, Dimension::Height);
}

fn shrink_buffer_height(cx: &mut Context) {
    cx.editor.resize_buffer(Resize::Shrink, Dimension::Height);
}

fn toggle_focus_window(cx: &mut Context) {
    cx.editor.toggle_focus_window();
}

fn goto_next_buffer(cx: &mut Context) {
    goto_buffer(cx.editor, Direction::Forward, cx.count());
}

fn goto_previous_buffer(cx: &mut Context) {
    goto_buffer(cx.editor, Direction::Backward, cx.count());
}

fn goto_buffer(editor: &mut Editor, direction: Direction, count: usize) {
    let current = view!(editor).doc;
    // The buffers of the bufferline: the tab page's with `[editor.bufferline] scope = "tab"`.
    let ids: Vec<DocumentId> = editor.bufferline_documents().map(|doc| doc.id()).collect();
    let Some(position) = ids.iter().position(|id| *id == current) else {
        return;
    };
    // Going around the buffers whole times changes nothing: a huge count (`99999999gn`)
    // would otherwise walk the cycle that many times.
    let count = count % ids.len();
    let index = match direction {
        Direction::Forward => (position + count) % ids.len(),
        Direction::Backward => (position + ids.len() - count) % ids.len(),
    };
    editor.switch(ids[index], Action::Replace);
}

fn extend_to_line_start(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    goto_line_start_impl(view, doc, Movement::Extend)
}

fn kill_to_line_start(cx: &mut Context) {
    delete_by_selection_insert_mode(
        cx,
        move |text, range| {
            let line = range.cursor_line(text);
            let first_char = text.line_to_char(line);
            let anchor = range.cursor(text);
            let head = if anchor == first_char && line != 0 {
                // select until previous line
                line_end_char_index(&text, line - 1)
            } else if let Some(pos) = text.line(line).first_non_whitespace_char() {
                if first_char + pos < anchor {
                    // select until first non-blank in line if cursor is after it
                    first_char + pos
                } else {
                    // select until start of line
                    first_char
                }
            } else {
                // select until start of line
                first_char
            };
            (head, anchor)
        },
        Direction::Backward,
    );
}

fn kill_to_line_end(cx: &mut Context) {
    delete_by_selection_insert_mode(
        cx,
        |text, range| {
            let line = range.cursor_line(text);
            let line_end_pos = line_end_char_index(&text, line);
            let pos = range.cursor(text);

            // if the cursor is on the newline char delete that
            if pos == line_end_pos {
                (pos, text.line_to_char(line + 1))
            } else {
                (pos, line_end_pos)
            }
        },
        Direction::Forward,
    );
}

fn goto_first_nonwhitespace(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);

    goto_first_nonwhitespace_impl(
        view,
        doc,
        if cx.editor.mode == Mode::Select {
            Movement::Extend
        } else {
            Movement::Move
        },
    )
}

fn extend_to_first_nonwhitespace(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    goto_first_nonwhitespace_impl(view, doc, Movement::Extend)
}

fn goto_first_nonwhitespace_impl(view: &mut View, doc: &mut Document, movement: Movement) {
    let text = doc.text().slice(..);

    let selection = doc.selection(view.id).clone().transform(|range| {
        let line = range.cursor_line(text);

        if let Some(pos) = text.line(line).first_non_whitespace_char() {
            let pos = pos + text.line_to_char(line);
            range.put_cursor(text, pos, movement == Movement::Extend)
        } else {
            range
        }
    });
    doc.set_selection(view.id, selection);
}

fn trim_selections(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);

    let ranges: SmallVec<[Range; 1]> = doc
        .selection(view.id)
        .iter()
        .filter_map(|range| {
            if range.is_empty() || range.slice(text).chars().all(|ch| ch.is_whitespace()) {
                return None;
            }
            let mut start = range.from();
            let mut end = range.to();
            start = movement::skip_while(text, start, |x| x.is_whitespace()).unwrap_or(start);
            end = movement::backwards_skip_while(text, end, |x| x.is_whitespace()).unwrap_or(end);
            Some(Range::new(start, end).with_direction(range.direction()))
        })
        .collect();

    if !ranges.is_empty() {
        let primary = doc.selection(view.id).primary();
        let idx = ranges
            .iter()
            .position(|range| range.overlaps(&primary))
            .unwrap_or(ranges.len() - 1);
        doc.set_selection(view.id, Selection::new(ranges, idx));
    } else {
        collapse_selection(cx);
        keep_primary_selection(cx);
    };
}

// align text in selection
#[allow(deprecated)]
fn align_selections(cx: &mut Context) {
    use helix_core::visual_coords_at_pos;

    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let selection = doc.selection(view.id);

    let tab_width = doc.tab_width();

    let mut column_widths: Vec<usize> = Vec::new();
    let mut coordinates = Vec::with_capacity(selection.len());

    let mut previous_line = usize::MAX;
    let mut col_idx = 0;
    let mut running_offset = 0;

    for range in selection {
        let coords = visual_coords_at_pos(text, range.head, tab_width);
        let anchor_coords = visual_coords_at_pos(text, range.anchor, tab_width);

        if coords.row != anchor_coords.row {
            cx.editor
                .set_error("align cannot work with multi line selections");
            return;
        }
        if coords.row != previous_line {
            col_idx = 0;
            running_offset = 0;
            previous_line = coords.row;
        }

        let width = coords.col - running_offset;

        match column_widths.get_mut(col_idx) {
            Some(n) => *n = (*n).max(width),
            None => column_widths.push(width),
        }

        coordinates.push(coords);

        running_offset += width;
        col_idx += 1;
    }

    let column_positions: Vec<_> = column_widths
        .into_iter()
        .scan(0, |sum, n| {
            *sum += n;
            Some(*sum)
        })
        .collect();

    previous_line = usize::MAX;

    let changes = coordinates
        .into_iter()
        .zip(selection)
        .map(|(coords, range)| {
            if coords.row != previous_line {
                col_idx = 0;
                running_offset = 0;
                previous_line = coords.row;
            }
            let current_inserts = column_positions[col_idx] - coords.col - running_offset;
            let insert_pos = range.from();

            col_idx += 1;
            running_offset += current_inserts;

            (
                insert_pos,
                insert_pos,
                Some(" ".repeat(current_inserts).into()),
            )
        });

    let transaction = Transaction::change(doc.text(), changes);
    doc.apply(&transaction, view.id);
    exit_select_mode(cx);
}

fn goto_window(cx: &mut Context, align: Align) {
    let count = cx.count() - 1;
    let config = cx.editor.config();
    let (view, doc) = current!(cx.editor);
    let view_offset = doc.view_offset(view.id);

    let height = view.inner_height(doc);

    // respect user given count if any
    // - 1 so we have at least one gap in the middle.
    // a height of 6 with padding of 3 on each side will keep shifting the view back and forth
    // as we type
    let scrolloff = config.scrolloff.vertical.min(height.saturating_sub(1) / 2);

    let last_visual_line = view.last_visual_line(doc);

    let visual_line = match align {
        Align::Top => view_offset.vertical_offset + scrolloff + count,
        Align::Center => view_offset.vertical_offset + (last_visual_line / 2),
        Align::Bottom => {
            view_offset.vertical_offset + last_visual_line.saturating_sub(scrolloff + count)
        }
    };
    let visual_line = visual_line
        .max(view_offset.vertical_offset + scrolloff)
        .min(view_offset.vertical_offset + last_visual_line.saturating_sub(scrolloff));

    let pos = view
        .pos_at_visual_coords(doc, visual_line as u16, 0, false)
        .expect("visual_line was constrained to the view area");

    let text = doc.text().slice(..);
    let selection = doc
        .selection(view.id)
        .clone()
        .transform(|range| range.put_cursor(text, pos, cx.editor.mode == Mode::Select));
    doc.set_selection(view.id, selection);
}

fn goto_window_top(cx: &mut Context) {
    goto_window(cx, Align::Top)
}

fn goto_window_center(cx: &mut Context) {
    goto_window(cx, Align::Center)
}

fn goto_window_bottom(cx: &mut Context) {
    goto_window(cx, Align::Bottom)
}

fn move_word_impl<F>(cx: &mut Context, move_fn: F)
where
    F: Fn(RopeSlice, &TextAnnotations, Range, usize) -> Range,
{
    let count = cx.count();
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let annotations = view.text_annotations(doc, None);

    let selection = doc
        .selection(view.id)
        .clone()
        .transform(move |range| move_fn(text, &annotations, range, count));
    doc.set_selection(view.id, selection);
}

/// A word motion: by sub-words instead with `[editor] subword-motions` (`w` stops at
/// `Http` and `Response` in `parseHttpResponse`, at `max` and `width` in `max_width`).
type WordMotion = fn(RopeSlice, &TextAnnotations, Range, usize) -> Range;

fn word_motion(cx: &Context, word: WordMotion, sub_word: WordMotion) -> WordMotion {
    if cx.editor.config().subword_motions {
        sub_word
    } else {
        word
    }
}

fn move_next_word_start(cx: &mut Context) {
    let motion = word_motion(
        cx,
        movement::move_next_word_start,
        movement::move_next_sub_word_start,
    );
    move_word_impl(cx, motion)
}

fn move_prev_word_start(cx: &mut Context) {
    let motion = word_motion(
        cx,
        movement::move_prev_word_start,
        movement::move_prev_sub_word_start,
    );
    move_word_impl(cx, motion)
}

fn move_prev_word_end(cx: &mut Context) {
    let motion = word_motion(
        cx,
        movement::move_prev_word_end,
        movement::move_prev_sub_word_end,
    );
    move_word_impl(cx, motion)
}

fn move_next_word_end(cx: &mut Context) {
    let motion = word_motion(
        cx,
        movement::move_next_word_end,
        movement::move_next_sub_word_end,
    );
    move_word_impl(cx, motion)
}

fn move_next_long_word_start(cx: &mut Context) {
    move_word_impl(cx, movement::move_next_long_word_start)
}

fn move_prev_long_word_start(cx: &mut Context) {
    move_word_impl(cx, movement::move_prev_long_word_start)
}

fn move_prev_long_word_end(cx: &mut Context) {
    move_word_impl(cx, movement::move_prev_long_word_end)
}

fn move_next_long_word_end(cx: &mut Context) {
    move_word_impl(cx, movement::move_next_long_word_end)
}

fn move_next_sub_word_start(cx: &mut Context) {
    move_word_impl(cx, movement::move_next_sub_word_start)
}

fn move_prev_sub_word_start(cx: &mut Context) {
    move_word_impl(cx, movement::move_prev_sub_word_start)
}

fn move_prev_sub_word_end(cx: &mut Context) {
    move_word_impl(cx, movement::move_prev_sub_word_end)
}

fn move_next_sub_word_end(cx: &mut Context) {
    move_word_impl(cx, movement::move_next_sub_word_end)
}

fn goto_para_impl<F>(cx: &mut Context, move_fn: F)
where
    F: Fn(RopeSlice, &TextAnnotations, Range, usize, Movement) -> Range + 'static,
{
    let count = cx.count();
    let motion = move |editor: &mut Editor| {
        let (view, doc) = current!(editor);
        let text = doc.text().slice(..);
        let annotations = view.text_annotations(doc, None);
        let behavior = if editor.mode == Mode::Select {
            Movement::Extend
        } else {
            Movement::Move
        };

        let selection = doc
            .selection(view.id)
            .clone()
            .transform(|range| move_fn(text, &annotations, range, count, behavior));

        drop(annotations);
        doc.set_selection(view.id, selection);
    };
    cx.editor.apply_motion(motion)
}

fn goto_prev_paragraph(cx: &mut Context) {
    goto_para_impl(cx, movement::move_prev_paragraph)
}

fn goto_next_paragraph(cx: &mut Context) {
    goto_para_impl(cx, movement::move_next_paragraph)
}

fn goto_file_start(cx: &mut Context) {
    goto_file_start_impl(cx, Movement::Move);
}

fn extend_to_file_start(cx: &mut Context) {
    goto_file_start_impl(cx, Movement::Extend);
}

fn goto_file_start_impl(cx: &mut Context, movement: Movement) {
    if cx.count.is_some() {
        goto_line_impl(cx, movement);
    } else {
        let (view, doc) = current!(cx.editor);
        let text = doc.text().slice(..);
        let selection = doc
            .selection(view.id)
            .clone()
            .transform(|range| range.put_cursor(text, 0, movement == Movement::Extend));
        push_jump(view, doc);
        doc.set_selection(view.id, selection);
    }
}

fn goto_file_end(cx: &mut Context) {
    goto_file_end_impl(cx, Movement::Move);
}

fn extend_to_file_end(cx: &mut Context) {
    goto_file_end_impl(cx, Movement::Extend)
}

fn goto_file_end_impl(cx: &mut Context, movement: Movement) {
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let pos = doc.text().len_chars();
    let selection = doc
        .selection(view.id)
        .clone()
        .transform(|range| range.put_cursor(text, pos, movement == Movement::Extend));
    push_jump(view, doc);
    doc.set_selection(view.id, selection);
}

fn goto_file(cx: &mut Context) {
    goto_file_impl(cx, Action::Replace);
}

fn goto_file_hsplit(cx: &mut Context) {
    goto_file_impl(cx, Action::HorizontalSplit);
}

fn goto_file_vsplit(cx: &mut Context) {
    goto_file_impl(cx, Action::VerticalSplit);
}

/// Returns true when a selection overlaps an LSP document link range.
fn selection_overlaps_document_link(
    selection: &Range,
    link: &helix_view::document::DocumentLink,
) -> bool {
    if selection.is_empty() {
        let pos = selection.from();
        link.start <= pos && pos < link.end
    } else {
        selection.from() < link.end && selection.to() > link.start
    }
}

/// Create a document link resolve request when the target isn't already present.
///
/// This only builds the LSP request. The request is awaited from a background
/// job so `goto_file_impl` does not block the UI thread while the language
/// server resolves the target.
fn resolve_document_link_request(
    editor: &Editor,
    link: &helix_view::document::DocumentLink,
) -> Option<impl Future<Output = helix_lsp::Result<helix_lsp::lsp::DocumentLink>> + Send + 'static>
{
    let language_server = editor.language_server_by_id(link.language_server_id)?;
    let supports_resolve = language_server
        .capabilities()
        .document_link_provider
        .as_ref()?
        .resolve_provider
        .unwrap_or(false);

    if !supports_resolve {
        return None;
    }

    language_server.resolve_document_link(link.link.clone())
}

/// Goto files/URLs in selection.
///
/// Prefers LSP document links when the cursor/selection overlaps a link range,
/// falling back to the built-in path/URL detection otherwise.
fn goto_file_impl(cx: &mut Context, action: Action) {
    let (view, doc) = current_ref!(cx.editor);
    let text = doc.text().clone();
    let selections = doc.selection(view.id).ranges().to_vec();
    let rel_path = doc
        .relative_path()
        .map(|path| path.parent().unwrap().to_path_buf())
        .unwrap_or_default();
    let text = text.slice(..);

    let mut lsp_targets = Vec::new();
    let mut lsp_targets_seen = HashSet::new();
    let mut unresolved_links = HashSet::new();
    let mut resolve_requests = Vec::new();
    let mut fallback_ranges = Vec::new();

    if doc.document_links.is_empty() {
        fallback_ranges.extend_from_slice(&selections);
    } else {
        for selection in &selections {
            let mut matched = false;
            for link in &doc.document_links {
                if !selection_overlaps_document_link(selection, link) {
                    continue;
                }
                matched = true;
                if let Some(target) = link.link.target.clone() {
                    if lsp_targets_seen.insert(target.clone()) {
                        lsp_targets.push(target);
                    }
                } else if unresolved_links.insert((link.start, link.end, link.language_server_id)) {
                    if let Some(request) = resolve_document_link_request(cx.editor, link) {
                        resolve_requests.push(request);
                    }
                }
            }
            if !matched {
                fallback_ranges.push(*selection);
            }
        }
    }

    for target in lsp_targets {
        open_url(cx, target, action);
    }

    if !resolve_requests.is_empty() {
        let rel_path = rel_path.clone();
        cx.jobs.callback(async move {
            let mut targets = Vec::new();
            let mut seen = HashSet::new();

            // Resolve links off the main thread, then hand the resulting URLs
            // back to the editor/compositor callback once all requests finish.
            for request in resolve_requests {
                match request.await {
                    Ok(link) => {
                        if let Some(target) = link.target {
                            if seen.insert(target.clone()) {
                                targets.push(target);
                            }
                        }
                    }
                    Err(err) => log::warn!("Failed to resolve document link: {err}"),
                }
            }

            Ok(Callback::EditorCompositor(Box::new(
                move |editor, compositor| {
                    for target in targets {
                        open_url_in_callback(editor, compositor, target, action, &rel_path);
                    }
                },
            )))
        });
    }

    if fallback_ranges.is_empty() {
        return;
    }

    let paths: Vec<_> = if fallback_ranges.len() == 1 && fallback_ranges[0].len() == 1 {
        let selection = fallback_ranges[0];
        // Cap the search at roughly 1k bytes around the cursor.
        let lookaround = 1000;
        let pos = text.char_to_byte(selection.cursor(text));
        let search_start = text
            .line_to_byte(text.byte_to_line(pos))
            .max(text.floor_char_boundary(pos.saturating_sub(lookaround)));
        let search_end = text
            .line_to_byte(text.byte_to_line(pos) + 1)
            .min(text.ceil_char_boundary(pos + lookaround));
        let search_range = text.byte_slice(search_start..search_end);
        // we also allow paths that are next to the cursor (can be ambiguous but
        // rarely so in practice) so that gf on quoted/braced path works (not sure about this
        // but apparently that is how gf has worked historically in helix)
        let path = find_paths(search_range, true)
            .take_while(|range| search_start + range.start <= pos + 1)
            .find(|range| pos <= search_start + range.end)
            .map(|range| Cow::from(search_range.byte_slice(range)));
        log::debug!("goto_file auto-detected path: {path:?}");
        let path = path.unwrap_or_else(|| selection.fragment(text));
        vec![path.into_owned()]
    } else {
        // Otherwise use each selection, trimmed.
        fallback_ranges
            .iter()
            .map(|range| range.fragment(text).trim().to_owned())
            .filter(|sel| !sel.is_empty())
            .collect()
    };

    for sel in paths {
        if let Ok(url) = Url::parse(&sel) {
            open_url(cx, url, action);
            continue;
        }

        // A `$` or `~` can be part of a file name (`posts.$slug.tsx`), so an existing literal path
        // wins over its expansion.
        let literal = rel_path.join(&sel);
        let path = &if literal.exists() {
            literal
        } else {
            rel_path.join(path::expand(&sel))
        };
        if path.is_dir() {
            let picker = ui::file_picker(cx.editor, path.into());
            cx.push_layer(Box::new(overlaid(
                picker,
                cx.editor.config().fullscreen_overlay,
            )));
        } else if let Err(e) = cx.editor.open(path, action) {
            cx.editor.set_error(format!("Open file failed: {:?}", e));
        }
    }
}

/// Opens the given url. If the URL points to a valid textual file it is open in helix.
/// Otherwise, the file is open using external program.
fn open_url(cx: &mut Context, url: Url, action: Action) {
    let doc = doc!(cx.editor);
    let rel_path = doc
        .relative_path()
        .map(|path| path.parent().unwrap().to_path_buf())
        .unwrap_or_default();

    if should_open_url_externally(&url) {
        return cx.jobs.callback(crate::open_external_url_callback(url));
    }

    let path = &rel_path.join(url.path());
    if path.is_dir() {
        let picker = ui::file_picker(cx.editor, path.into());
        cx.push_layer(Box::new(overlaid(
            picker,
            cx.editor.config().fullscreen_overlay,
        )));
    } else if let Err(e) = cx.editor.open(path, action) {
        cx.editor.set_error(format!("Open file failed: {:?}", e));
    }
}

/// Open a URL from an editor/compositor callback.
///
/// This mirrors `open_url` but does not require a full `Context`, which makes
/// it usable from async job completions such as deferred document link
/// resolves.
fn open_url_in_callback(
    editor: &mut Editor,
    compositor: &mut Compositor,
    url: Url,
    action: Action,
    rel_path: &Path,
) {
    if should_open_url_externally(&url) {
        tokio::spawn(async move {
            match crate::open_external_url_callback(url).await {
                Ok(callback) => job::dispatch_callback(callback).await,
                Err(err) => status::report(err).await,
            }
        });
        return;
    }

    let path = &rel_path.join(url.path());
    if path.is_dir() {
        let picker = ui::file_picker(editor, path.into());
        compositor.push(Box::new(overlaid(
            picker,
            editor.config().fullscreen_overlay,
        )));
    } else if let Err(e) = editor.open(path, action) {
        editor.set_error(format!("Open file failed: {:?}", e));
    }
}

/// Returns whether a URL should opened externally.
///
/// Non-`file` URLs always open externally. `file` URLs are opened externally
/// only when the target looks like a binary file (a non-textual file that can't
/// be viewed in helix).
fn should_open_url_externally(url: &Url) -> bool {
    if url.scheme() != "file" {
        return true;
    }

    let is_binary = std::fs::File::open(url.path()).and_then(|file| {
        // Read up to 1kb to detect the content type
        let mut read_buffer = Vec::new();
        let n = file.take(1024).read_to_end(&mut read_buffer)?;
        Ok(crate::is_binary(&read_buffer[..n]))
    });

    matches!(is_binary, Ok(true))
}

fn extend_word_impl<F>(cx: &mut Context, extend_fn: F)
where
    F: Fn(RopeSlice, &TextAnnotations, Range, usize) -> Range,
{
    let count = cx.count();
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let annotations = view.text_annotations(doc, None);

    let selection = doc.selection(view.id).clone().transform(|range| {
        let word = extend_fn(text, &annotations, range, count);
        let pos = word.cursor(text);
        range.put_cursor(text, pos, true)
    });

    drop(annotations);
    doc.set_selection(view.id, selection);
}

fn extend_next_word_start(cx: &mut Context) {
    let motion = word_motion(
        cx,
        movement::move_next_word_start,
        movement::move_next_sub_word_start,
    );
    extend_word_impl(cx, motion)
}

fn extend_prev_word_start(cx: &mut Context) {
    let motion = word_motion(
        cx,
        movement::move_prev_word_start,
        movement::move_prev_sub_word_start,
    );
    extend_word_impl(cx, motion)
}

fn extend_next_word_end(cx: &mut Context) {
    let motion = word_motion(
        cx,
        movement::move_next_word_end,
        movement::move_next_sub_word_end,
    );
    extend_word_impl(cx, motion)
}

fn extend_prev_word_end(cx: &mut Context) {
    let motion = word_motion(
        cx,
        movement::move_prev_word_end,
        movement::move_prev_sub_word_end,
    );
    extend_word_impl(cx, motion)
}

fn extend_next_long_word_start(cx: &mut Context) {
    extend_word_impl(cx, movement::move_next_long_word_start)
}

fn extend_prev_long_word_start(cx: &mut Context) {
    extend_word_impl(cx, movement::move_prev_long_word_start)
}

fn extend_prev_long_word_end(cx: &mut Context) {
    extend_word_impl(cx, movement::move_prev_long_word_end)
}

fn extend_next_long_word_end(cx: &mut Context) {
    extend_word_impl(cx, movement::move_next_long_word_end)
}

fn extend_next_sub_word_start(cx: &mut Context) {
    extend_word_impl(cx, movement::move_next_sub_word_start)
}

fn extend_prev_sub_word_start(cx: &mut Context) {
    extend_word_impl(cx, movement::move_prev_sub_word_start)
}

fn extend_prev_sub_word_end(cx: &mut Context) {
    extend_word_impl(cx, movement::move_prev_sub_word_end)
}

fn extend_next_sub_word_end(cx: &mut Context) {
    extend_word_impl(cx, movement::move_next_sub_word_end)
}

fn find_char(cx: &mut Context, direction: Direction, inclusive: bool, extend: bool) {
    // TODO: count is reset to 1 before next key so we move it into the closure here.
    // Would be nice to carry over.
    let count = cx.count();

    // need to wait for next key
    cx.on_next_key(move |cx, event| {
        let motion: Motion = if event.code == KeyCode::Enter {
            Box::new(move |editor: &mut Editor| {
                find_char_impl(
                    editor,
                    &match direction {
                        Direction::Forward => find_next_char_impl,
                        Direction::Backward => find_prev_char_impl,
                    },
                    inclusive,
                    extend,
                    |g: RopeSlice| rope_is_line_ending(g),
                    count,
                );
            })
        } else if let Some(ch) = match event.code {
            KeyCode::Tab => Some('\t'),
            KeyCode::Char(ch) => Some(ch),
            _ => None,
        } {
            Box::new(move |editor: &mut Editor| {
                let (view, doc) = current!(editor);
                let text = doc.text().slice(..);

                let selection = doc.selection(view.id).clone().transform(|range| {
                    let cursor_anchor = range.cursor(text);
                    let cursor_head = next_grapheme_boundary(text, cursor_anchor);

                    let search_start_pos = match (inclusive, direction) {
                        (true, Direction::Forward) => cursor_head,
                        (true, Direction::Backward) => cursor_anchor,
                        (false, Direction::Forward) => cursor_head + 1,
                        (false, Direction::Backward) => cursor_anchor.saturating_sub(1),
                    };

                    match direction {
                        Direction::Forward => {
                            search::find_nth_next(text, ch, search_start_pos, count)
                        }
                        Direction::Backward => {
                            search::find_nth_prev(text, ch, search_start_pos, count)
                        }
                    }
                    .map(|pos| match (inclusive, direction) {
                        (true, Direction::Forward) => pos,
                        (true, Direction::Backward) => pos,
                        (false, Direction::Forward) => pos - 1,
                        (false, Direction::Backward) => pos + 1,
                    })
                    .map_or(range, |pos| {
                        if extend {
                            range.put_cursor(text, pos, true)
                        } else {
                            Range::point(range.cursor(text)).put_cursor(text, pos, true)
                        }
                    })
                });

                doc.set_selection(view.id, selection);
            })
        } else {
            return;
        };

        cx.editor.apply_motion(motion);
    })
}

#[inline]
fn find_char_impl<F, M: GraphemeMatcher + Copy>(
    editor: &mut Editor,
    search_fn: &F,
    inclusive: bool,
    extend: bool,
    matcher: M,
    count: usize,
) where
    F: Fn(RopeSlice, &TextAnnotations, M, usize, usize, bool) -> Option<usize> + 'static,
{
    let (view, doc) = current!(editor);
    let text = doc.text().slice(..);
    let annotations = view.text_annotations(doc, None);

    let selection = doc.selection(view.id).clone().transform(|range| {
        search_fn(
            text,
            &annotations,
            matcher,
            range.cursor(text),
            count,
            inclusive,
        )
        .map_or(range, |pos| {
            if extend {
                range.put_cursor(text, pos, true)
            } else {
                Range::point(range.cursor(text)).put_cursor(text, pos, true)
            }
        })
    });
    drop(annotations);
    doc.set_selection(view.id, selection);
}

fn find_next_char_impl(
    text: RopeSlice,
    annotations: &TextAnnotations,
    matcher: impl GraphemeMatcher,
    pos: usize,
    n: usize,
    inclusive: bool,
) -> Option<usize> {
    if inclusive {
        search::find_folded_nth_next(text, &annotations.folds, matcher, pos, n)
    } else {
        let n = match text
            .folded_graphemes_at(&annotations.folds, text.char_to_byte(pos))
            .nth(1)
        {
            Some(g) if matcher.grapheme_match(g) => n + 1,
            _ => n,
        };
        search::find_folded_nth_next(text, &annotations.folds, matcher, pos, n)
            .map(|idx| prev_folded_grapheme_boundary(text, &annotations.folds, idx))
    }
}

fn find_prev_char_impl(
    text: RopeSlice,
    annotations: &TextAnnotations,
    matcher: impl GraphemeMatcher,
    pos: usize,
    n: usize,
    inclusive: bool,
) -> Option<usize> {
    if inclusive {
        search::find_folded_nth_prev(text, &annotations.folds, matcher, pos, n)
    } else {
        let n = match text
            .folded_graphemes_at(&annotations.folds, text.char_to_byte(pos))
            .prev()
        {
            Some(g) if matcher.grapheme_match(g) => n + 1,
            _ => n,
        };
        search::find_folded_nth_prev(text, &annotations.folds, matcher, pos, n)
            .map(|idx| next_folded_grapheme_boundary(text, &annotations.folds, idx))
    }
}

fn find_till_char(cx: &mut Context) {
    find_char(cx, Direction::Forward, false, false);
}

fn find_next_char(cx: &mut Context) {
    find_char(cx, Direction::Forward, true, false)
}

fn extend_till_char(cx: &mut Context) {
    find_char(cx, Direction::Forward, false, true)
}

fn extend_next_char(cx: &mut Context) {
    find_char(cx, Direction::Forward, true, true)
}

fn till_prev_char(cx: &mut Context) {
    find_char(cx, Direction::Backward, false, false)
}

fn find_prev_char(cx: &mut Context) {
    find_char(cx, Direction::Backward, true, false)
}

fn extend_till_prev_char(cx: &mut Context) {
    find_char(cx, Direction::Backward, false, true)
}

fn extend_prev_char(cx: &mut Context) {
    find_char(cx, Direction::Backward, true, true)
}

fn repeat_last_motion(cx: &mut Context) {
    cx.editor.repeat_last_motion(cx.count())
}

/// The name of `repeat_last_insert`, which the editor view runs itself for a key.
pub const REPEAT_LAST_INSERT: &str = "repeat_last_insert";

/// `.`: the command that entered insert mode last, and what was typed there, again. From a
/// key the editor view replays it at once; from elsewhere (the command palette) it does once
/// the command returned, and what a key's handling does after its command is done here.
fn repeat_last_insert(cx: &mut Context) {
    let count = cx.count();
    cx.callback.push(Box::new(move |compositor, cx| {
        let Some(view) = compositor.find::<ui::EditorView>() else {
            return;
        };
        let mut cxt = Context {
            editor: cx.editor,
            count: None,
            register: None,
            callback: Vec::new(),
            on_next_key_callback: None,
            jobs: cx.jobs,
            plugin_manager: cx.plugin_manager.clone(),
        };
        view.repeat_last_insert(&mut cxt, count);
        let callbacks = std::mem::take(&mut cxt.callback);
        let config = cxt.editor.config();
        let mode = cxt.editor.mode();
        let (view, doc) = current!(cxt.editor);
        view.ensure_cursor_in_view(doc, config.scrolloff);
        if mode != Mode::Insert {
            doc.append_changes_to_history(view);
        }
        for callback in callbacks {
            callback(compositor, cx);
        }
    }));
}

fn replace(cx: &mut Context) {
    let mut buf = [0u8; 4]; // To hold utf8 encoded char.

    // need to wait for next key
    cx.on_next_key(move |cx, event| {
        let (view, doc) = current!(cx.editor);
        let ch: Option<&str> = match event {
            KeyEvent {
                code: KeyCode::Enter,
                ..
            } => Some(doc.line_ending.as_str()),
            KeyEvent {
                code: KeyCode::Tab, ..
            } => Some("\t"),
            _ => event
                .unmodified_char()
                .map(|ch| &*ch.encode_utf8(&mut buf[..])),
        };

        let selection = doc.selection(view.id);

        if let Some(ch) = ch {
            let transaction = Transaction::change_by_selection(doc.text(), selection, |range| {
                if !range.is_empty() {
                    let text: Tendril = doc
                        .text()
                        .slice(range.from()..range.to())
                        .graphemes()
                        .map(|_g| ch)
                        .collect();
                    (range.from(), range.to(), Some(text))
                } else {
                    // No change.
                    (range.from(), range.to(), None)
                }
            });

            doc.apply(&transaction, view.id);
            exit_select_mode(cx);
        }
    })
}

#[inline]
fn switch_case_impl<F>(cx: &mut Context, change_fn: F)
where
    F: for<'a> Fn(&mut (dyn Iterator<Item = char> + 'a)) -> Tendril,
{
    let (view, doc) = current!(cx.editor);
    let view_id = view.id;

    let selection = doc.selection(view_id);

    let transaction = {
        Transaction::change_by_selection(doc.text(), selection, |range| {
            let mut chars = range.slice(doc.text().slice(..)).chars();
            let text: Tendril = change_fn(&mut chars);
            (range.from(), range.to(), Some(text))
        })
    };

    doc.apply(&transaction, view_id);
    exit_select_mode(cx);
}

fn switch_to_pascal_case(cx: &mut Context) {
    switch_case_impl(cx, |chars| case_conversion::to_pascal_case(chars))
}

fn switch_to_camel_case(cx: &mut Context) {
    switch_case_impl(cx, |chars| case_conversion::to_camel_case(chars))
}

fn switch_to_lowercase(cx: &mut Context) {
    switch_case_impl(cx, |chars| case_conversion::to_lowercase(chars))
}

fn switch_to_uppercase(cx: &mut Context) {
    switch_case_impl(cx, |chars| case_conversion::to_uppercase(chars))
}

fn switch_to_alternate_case(cx: &mut Context) {
    switch_case_impl(cx, |chars| case_conversion::to_alternate_case(chars))
}

fn switch_to_title_case(cx: &mut Context) {
    switch_case_impl(cx, |chars| case_conversion::to_title_case(chars))
}

fn switch_to_sentence_case(cx: &mut Context) {
    switch_case_impl(cx, |chars| case_conversion::to_sentence_case(chars))
}

fn switch_to_snake_case(cx: &mut Context) {
    switch_case_impl(cx, |chars| case_conversion::to_snake_case(chars))
}

fn switch_to_kebab_case(cx: &mut Context) {
    switch_case_impl(cx, |chars| case_conversion::to_kebab_case(chars))
}

pub fn scroll(cx: &mut Context, offset: usize, direction: Direction, sync_cursor: bool) {
    use Direction::*;
    let config = cx.editor.config();
    let (view, doc) = current!(cx.editor);
    let mut view_offset = doc.view_offset(view.id);

    let range = doc.selection(view.id).primary();
    let text = doc.text().slice(..);

    let cursor = range.cursor(text);
    let height = view.inner_height(doc);

    let scrolloff = config.scrolloff.vertical.min(height.saturating_sub(1) / 2);
    let offset = match direction {
        Forward => offset as isize,
        Backward => -(offset as isize),
    };

    let doc_text = doc.text().slice(..);
    let viewport = view.inner_area(doc);
    let text_fmt = doc.text_format(viewport.width, None);
    (view_offset.anchor, view_offset.vertical_offset) = char_idx_at_visual_offset(
        doc_text,
        view_offset.anchor,
        view_offset.vertical_offset as isize + offset,
        0,
        &text_fmt,
        // &annotations,
        &view.text_annotations(&*doc, None),
    );
    doc.set_view_offset(view.id, view_offset);

    let doc_text = doc.text().slice(..);
    let mut annotations = view.text_annotations(&*doc, None);

    if sync_cursor {
        let movement = match cx.editor.mode {
            Mode::Select => Movement::Extend,
            _ => Movement::Move,
        };
        // TODO: When inline diagnostics gets merged- 1. move_vertically_visual removes
        // line annotations/diagnostics so the cursor may jump further than the view.
        // 2. If the cursor lands on a complete line of virtual text, the cursor will
        // jump a different distance than the view.
        let selection = doc.selection(view.id).clone().transform(|range| {
            move_vertically_visual(
                doc_text,
                range,
                direction,
                offset.unsigned_abs(),
                movement,
                &text_fmt,
                &mut annotations,
            )
        });
        drop(annotations);
        doc.set_selection(view.id, selection);
        return;
    }

    let view_offset = doc.view_offset(view.id);

    let mut head;
    match direction {
        Forward => {
            let off;
            (head, off) = char_idx_at_visual_offset(
                doc_text,
                view_offset.anchor,
                (view_offset.vertical_offset + scrolloff) as isize,
                0,
                &text_fmt,
                &annotations,
            );
            if off != 0 {
                head = next_grapheme_boundary(doc_text, head);
            }
            if head <= cursor {
                return;
            }
        }
        Backward => {
            head = char_idx_at_visual_offset(
                doc_text,
                view_offset.anchor,
                (view_offset.vertical_offset + height.saturating_sub(scrolloff + 1)) as isize,
                0,
                &text_fmt,
                &annotations,
            )
            .0;
            if head >= cursor {
                return;
            }
        }
    }

    let anchor = if cx.editor.mode == Mode::Select {
        range.anchor
    } else {
        head
    };

    // replace primary selection with an empty selection at cursor pos
    let prim_sel = Range::new(anchor, head);
    let mut sel = doc.selection(view.id).clone();
    let idx = sel.primary_index();
    sel = sel.replace(idx, prim_sel);
    drop(annotations);
    doc.set_selection(view.id, sel);
}

/// Runs a scroll command, then lets the view glide from where it was to where the command
/// put it, with `[editor.smooth-scroll]` enabled (only the drawing is animated).
fn smoothly(cx: &mut Context, scroll: impl FnOnce(&mut Context)) {
    let (view, doc) = current_ref!(cx.editor);
    let (view_id, from) = (view.id, doc.view_offset(view.id));
    scroll(cx);
    cx.editor.animate_scroll(view_id, from);
}

fn page_up(cx: &mut Context) {
    smoothly(cx, |cx| {
        let (view, doc) = current_ref!(cx.editor);
        let offset = view.inner_height(doc);
        scroll(cx, offset, Direction::Backward, false);
    });
}

fn page_down(cx: &mut Context) {
    smoothly(cx, |cx| {
        let (view, doc) = current_ref!(cx.editor);
        let offset = view.inner_height(doc);
        scroll(cx, offset, Direction::Forward, false);
    });
}

fn half_page_up(cx: &mut Context) {
    smoothly(cx, |cx| {
        let (view, doc) = current_ref!(cx.editor);
        let offset = view.inner_height(doc) / 2;
        scroll(cx, offset, Direction::Backward, false);
    });
}

fn half_page_down(cx: &mut Context) {
    smoothly(cx, |cx| {
        let (view, doc) = current_ref!(cx.editor);
        let offset = view.inner_height(doc) / 2;
        scroll(cx, offset, Direction::Forward, false);
    });
}

fn page_cursor_up(cx: &mut Context) {
    smoothly(cx, |cx| {
        let (view, doc) = current_ref!(cx.editor);
        let offset = view.inner_height(doc);
        scroll(cx, offset, Direction::Backward, true);
    });
}

fn page_cursor_down(cx: &mut Context) {
    smoothly(cx, |cx| {
        let (view, doc) = current_ref!(cx.editor);
        let offset = view.inner_height(doc);
        scroll(cx, offset, Direction::Forward, true);
    });
}

fn page_cursor_half_up(cx: &mut Context) {
    smoothly(cx, |cx| {
        let (view, doc) = current_ref!(cx.editor);
        let offset = view.inner_height(doc) / 2;
        scroll(cx, offset, Direction::Backward, true);
    });
}

fn page_cursor_half_down(cx: &mut Context) {
    smoothly(cx, |cx| {
        let (view, doc) = current_ref!(cx.editor);
        let offset = view.inner_height(doc) / 2;
        scroll(cx, offset, Direction::Forward, true);
    });
}

#[allow(deprecated)]
// currently uses the deprecated `visual_coords_at_pos`/`pos_at_visual_coords` functions
// as this function ignores softwrapping (and virtual text) and instead only cares
// about "text visual position"
//
// TODO: implement a variant of that uses visual lines and respects virtual text
fn copy_selection_on_line(cx: &mut Context, direction: Direction) {
    use helix_core::{pos_at_visual_coords, visual_coords_at_pos};

    let count = cx.count();
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let selection = doc.selection(view.id);
    // Each copy lands on a different line, so the line count bounds the copies.
    let copies = count.min(text.len_lines());
    let mut ranges = SmallVec::with_capacity(selection.ranges().len() * (copies + 1));
    ranges.extend_from_slice(selection.ranges());
    let mut primary_index = 0;
    for range in selection.iter() {
        let is_primary = *range == selection.primary();

        // The range is always head exclusive
        let (head, anchor) = if range.anchor < range.head {
            (range.head - 1, range.anchor)
        } else {
            (range.head, range.anchor.saturating_sub(1))
        };

        let tab_width = doc.tab_width();

        let head_pos = visual_coords_at_pos(text, head, tab_width);
        let anchor_pos = visual_coords_at_pos(text, anchor, tab_width);

        let height = std::cmp::max(head_pos.row, anchor_pos.row)
            - std::cmp::min(head_pos.row, anchor_pos.row)
            + 1;

        if is_primary {
            primary_index = ranges.len();
        }
        ranges.push(*range);

        let mut sels = 0;
        let mut i = 0;
        while sels < count {
            let offset = (i + 1) * height;

            let anchor_row = match direction {
                Direction::Forward => anchor_pos.row + offset,
                Direction::Backward => anchor_pos.row.saturating_sub(offset),
            };

            let head_row = match direction {
                Direction::Forward => head_pos.row + offset,
                Direction::Backward => head_pos.row.saturating_sub(offset),
            };

            if anchor_row >= text.len_lines() || head_row >= text.len_lines() {
                break;
            }

            let anchor =
                pos_at_visual_coords(text, Position::new(anchor_row, anchor_pos.col), tab_width);
            let head = pos_at_visual_coords(text, Position::new(head_row, head_pos.col), tab_width);

            // skip lines that are too short
            if visual_coords_at_pos(text, anchor, tab_width).col == anchor_pos.col
                && visual_coords_at_pos(text, head, tab_width).col == head_pos.col
            {
                if is_primary {
                    primary_index = ranges.len();
                }
                // This is Range::new(anchor, head), but it will place the cursor on the correct column
                ranges.push(Range::point(anchor).put_cursor(text, head, true));
                sels += 1;
            }

            if anchor_row == 0 && head_row == 0 {
                break;
            }

            i += 1;
        }
    }

    let selection = Selection::new(ranges, primary_index);
    doc.set_selection(view.id, selection);
}

fn copy_selection_on_prev_line(cx: &mut Context) {
    copy_selection_on_line(cx, Direction::Backward)
}

fn copy_selection_on_next_line(cx: &mut Context) {
    copy_selection_on_line(cx, Direction::Forward)
}

fn select_all(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);

    let end = doc.text().len_chars();
    doc.set_selection(view.id, Selection::single(0, end))
}

fn select_regex(cx: &mut Context) {
    let reg = cx.register.unwrap_or('/');
    ui::regex_prompt(
        cx,
        "select:".into(),
        Some(reg),
        ui::completers::none,
        move |cx, regex, event| {
            let (view, doc) = current!(cx.editor);
            if !matches!(event, PromptEvent::Update | PromptEvent::Validate) {
                return;
            }
            let text = doc.text().slice(..);
            if let Some(selection) =
                selection::select_on_matches(text, doc.selection(view.id), &regex)
            {
                doc.set_selection(view.id, selection);
            } else if event == PromptEvent::Validate {
                cx.editor.set_error("nothing selected");
            }
        },
    );
}

fn split_selection(cx: &mut Context) {
    let reg = cx.register.unwrap_or('/');
    ui::regex_prompt(
        cx,
        "split:".into(),
        Some(reg),
        ui::completers::none,
        move |cx, regex, event| {
            let (view, doc) = current!(cx.editor);
            if !matches!(event, PromptEvent::Update | PromptEvent::Validate) {
                return;
            }
            let text = doc.text().slice(..);
            let selection = selection::split_on_matches(text, doc.selection(view.id), &regex);
            doc.set_selection(view.id, selection);
        },
    );
}

fn split_selection_on_newline(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let selection = selection::split_on_newline(text, doc.selection(view.id));
    doc.set_selection(view.id, selection);
}

fn merge_selections(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let selection = doc.selection(view.id).clone().merge_ranges();
    doc.set_selection(view.id, selection);
}

fn merge_consecutive_selections(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let selection = doc.selection(view.id).clone().merge_consecutive_ranges();
    doc.set_selection(view.id, selection);
}

#[allow(clippy::too_many_arguments)]
fn search_impl(
    editor: &mut Editor,
    regex: &rope::Regex,
    movement: Movement,
    direction: Direction,
    scrolloff: ScrolloffConfig,
    wrap_around: bool,
    show_warnings: bool,
) {
    let (view, doc) = current!(editor);
    let text = doc.text().slice(..);
    let selection = doc.selection(view.id);

    // Get the right side of the primary block cursor for forward search, or the
    // grapheme before the start of the selection for reverse search.
    let start = match direction {
        Direction::Forward => text.char_to_byte(graphemes::ensure_grapheme_boundary_next(
            text,
            selection.primary().to(),
        )),
        Direction::Backward => text.char_to_byte(graphemes::ensure_grapheme_boundary_prev(
            text,
            selection.primary().from(),
        )),
    };

    // A regex::Match returns byte-positions in the str. In the case where we
    // do a reverse search and wraparound to the end, we don't need to search
    // the text before the current cursor position for matches, but by slicing
    // it out, we need to add it back to the position of the selection.
    let doc = doc!(editor).text().slice(..);

    // use find_at to find the next match after the cursor, loop around the end
    // Careful, `Regex` uses `bytes` as offsets, not character indices!
    let mut mat = match direction {
        Direction::Forward => regex.find(doc.regex_input_at_bytes(start..)),
        Direction::Backward => regex.find_iter(doc.regex_input_at_bytes(..start)).last(),
    };

    if mat.is_none() {
        if wrap_around {
            mat = match direction {
                Direction::Forward => regex.find(doc.regex_input()),
                Direction::Backward => regex.find_iter(doc.regex_input_at_bytes(start..)).last(),
            };
        }
        if show_warnings {
            if wrap_around && mat.is_some() {
                editor.set_status("Wrapped around document");
            } else {
                editor.set_error("No more matches");
            }
        }
    }

    let (view, doc) = current!(editor);
    let text = doc.text().slice(..);
    let selection = doc.selection(view.id);

    if let Some(mat) = mat {
        let start = text.byte_to_char(mat.start());
        let end = text.byte_to_char(mat.end());

        if end == 0 {
            // skip empty matches that don't make sense
            return;
        }

        // Determine range direction based on the primary range
        let primary = selection.primary();
        let range = Range::new(start, end).with_direction(primary.direction());

        let selection = match movement {
            Movement::Extend => selection.clone().push(range),
            Movement::Move => selection.clone().replace(selection.primary_index(), range),
        };

        doc.set_selection(view.id, selection);
        view.ensure_cursor_in_view_center(doc, scrolloff);
    };
}

fn search_completions(cx: &mut Context, reg: Option<char>) -> Vec<String> {
    let mut items = reg
        .and_then(|reg| cx.editor.registers.read(reg, cx.editor))
        .map_or(Vec::new(), |reg| reg.take(200).collect());
    items.sort_unstable();
    items.dedup();
    items.into_iter().map(|value| value.to_string()).collect()
}

fn search(cx: &mut Context) {
    searcher(cx, Direction::Forward)
}

fn rsearch(cx: &mut Context) {
    searcher(cx, Direction::Backward)
}

fn searcher(cx: &mut Context, direction: Direction) {
    let reg = cx.register.unwrap_or('/');
    let config = cx.editor.config();
    let scrolloff = config.scrolloff;
    let wrap_around = config.search.wrap_around;
    let movement = if cx.editor.mode() == Mode::Select {
        Movement::Extend
    } else {
        Movement::Move
    };

    // TODO: could probably share with select_on_matches?
    let completions = search_completions(cx, Some(reg));

    ui::regex_prompt(
        cx,
        "Search".into(),
        Some(reg),
        move |_editor: &Editor, input: &str| {
            completions
                .iter()
                .filter(|comp| comp.starts_with(input))
                .map(|comp| (0.., comp.clone().into()))
                .collect()
        },
        move |cx, regex, event| {
            if event == PromptEvent::Validate {
                cx.editor.registers.last_search_register = reg;
            } else if event != PromptEvent::Update {
                return;
            }
            search_impl(
                cx.editor,
                &regex,
                movement,
                direction,
                scrolloff,
                wrap_around,
                false,
            );
        },
    );
}

fn search_next_or_prev_impl(cx: &mut Context, movement: Movement, direction: Direction) {
    let count = cx.count();
    let register = cx
        .register
        .unwrap_or(cx.editor.registers.last_search_register);
    let config = cx.editor.config();
    let scrolloff = config.scrolloff;
    if let Some(query) = cx.editor.registers.first(register, cx.editor) {
        let search_config = &config.search;
        let case_insensitive = if search_config.smart_case {
            !query.chars().any(char::is_uppercase)
        } else {
            false
        };
        let wrap_around = search_config.wrap_around;
        let is_crlf = doc!(cx.editor).line_ending == LineEnding::Crlf;
        if let Ok(regex) = rope::RegexBuilder::new()
            .syntax(
                rope::Config::new()
                    .case_insensitive(case_insensitive)
                    .multi_line(true)
                    .crlf(is_crlf),
            )
            .build(&query)
        {
            let primary = |editor: &Editor| {
                let (view, doc) = current_ref!(editor);
                doc.selection(view.id).primary()
            };
            // A count can be up to 100 million: stop once a step stops moving (no more
            // matches) and skip whole laps once wrapping around comes back to the
            // first match, instead of running one search per step.
            let mut first = None;
            let mut step = 0;
            while step < count {
                let before = primary(cx.editor);
                search_impl(
                    cx.editor,
                    &regex,
                    movement,
                    direction,
                    scrolloff,
                    wrap_around,
                    true,
                );
                step += 1;
                let after = primary(cx.editor);
                if after == before {
                    break;
                }
                match first {
                    None => first = Some((after, step)),
                    Some((first_range, first_step)) if after == first_range => {
                        let lap = step - first_step;
                        step += (count - step) / lap * lap;
                    }
                    Some(_) => {}
                }
            }
        } else {
            let error = format!("Invalid regex: {}", query);
            cx.editor.set_error(error);
        }
    }
}

fn search_next(cx: &mut Context) {
    search_next_or_prev_impl(cx, Movement::Move, Direction::Forward);
}

fn search_prev(cx: &mut Context) {
    search_next_or_prev_impl(cx, Movement::Move, Direction::Backward);
}
fn extend_search_next(cx: &mut Context) {
    search_next_or_prev_impl(cx, Movement::Extend, Direction::Forward);
}

fn extend_search_prev(cx: &mut Context) {
    search_next_or_prev_impl(cx, Movement::Extend, Direction::Backward);
}

fn search_selection(cx: &mut Context) {
    search_selection_impl(cx, false)
}

fn search_selection_detect_word_boundaries(cx: &mut Context) {
    search_selection_impl(cx, true)
}

fn search_selection_impl(cx: &mut Context, detect_word_boundaries: bool) {
    fn is_at_word_start(text: RopeSlice, index: usize) -> bool {
        // This can happen when the cursor is at the last character in
        // the document +1 (ge + j), in this case text.char(index) will panic as
        // it will index out of bounds. See https://github.com/helix-editor/helix/issues/12609
        if index == text.len_chars() {
            return false;
        }
        let ch = text.char(index);
        if index == 0 {
            return char_is_word(ch);
        }
        let prev_ch = text.char(index - 1);

        !char_is_word(prev_ch) && char_is_word(ch)
    }

    fn is_at_word_end(text: RopeSlice, index: usize) -> bool {
        if index == 0 || index == text.len_chars() {
            return false;
        }
        let ch = text.char(index);
        let prev_ch = text.char(index - 1);

        char_is_word(prev_ch) && !char_is_word(ch)
    }

    let register = cx.register.unwrap_or('/');
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);

    let regex = doc
        .selection(view.id)
        .iter()
        .map(|selection| {
            let add_boundary_prefix =
                detect_word_boundaries && is_at_word_start(text, selection.from());
            let add_boundary_suffix =
                detect_word_boundaries && is_at_word_end(text, selection.to());

            let prefix = if add_boundary_prefix { "\\b" } else { "" };
            let suffix = if add_boundary_suffix { "\\b" } else { "" };

            let word = regex::escape(&selection.fragment(text));
            format!("{}{}{}", prefix, word, suffix)
        })
        .collect::<HashSet<_>>() // Collect into hashset to deduplicate identical regexes
        .into_iter()
        .collect::<Vec<_>>()
        .join("|");

    let msg = format!("register '{}' set to '{}'", register, &regex);
    match cx.editor.registers.push(register, regex) {
        Ok(_) => {
            cx.editor.registers.last_search_register = register;
            cx.editor.set_status(msg)
        }
        Err(err) => cx.editor.set_error(err.to_string()),
    }
}

fn make_search_word_bounded(cx: &mut Context) {
    // Defaults to the active search register instead `/` to be more ergonomic assuming most people
    // would use this command following `search_selection`. This avoids selecting the register
    // twice.
    let register = cx
        .register
        .unwrap_or(cx.editor.registers.last_search_register);
    let regex = match cx.editor.registers.first(register, cx.editor) {
        Some(regex) => regex,
        None => return,
    };
    let start_anchored = regex.starts_with("\\b");
    let end_anchored = regex.ends_with("\\b");

    if start_anchored && end_anchored {
        return;
    }

    let mut new_regex = String::with_capacity(
        regex.len() + if start_anchored { 0 } else { 2 } + if end_anchored { 0 } else { 2 },
    );

    if !start_anchored {
        new_regex.push_str("\\b");
    }
    new_regex.push_str(&regex);
    if !end_anchored {
        new_regex.push_str("\\b");
    }

    let msg = format!("register '{}' set to '{}'", register, &new_regex);
    match cx.editor.registers.push(register, new_regex) {
        Ok(_) => {
            cx.editor.registers.last_search_register = register;
            cx.editor.set_status(msg)
        }
        Err(err) => cx.editor.set_error(err.to_string()),
    }
}

fn global_search(cx: &mut Context) {
    #[derive(Debug)]
    struct FileResult {
        path: PathBuf,
        /// 0 indexed lines
        line_num: usize,
        /// Start of the match, in chars from the start of the line. Chars, not bytes: a
        /// file that isn't UTF-8 is searched as converted (lossily) to UTF-8, but opened in
        /// its own encoding, where the same text takes a different number of bytes.
        match_start: usize,
        /// End of the match, in chars from the start of the line
        match_end: usize,
        /// The open buffer (and its version) the match was found in; `None` when the
        /// file was searched on disk.
        searched: Option<(DocumentId, i32)>,
    }

    impl FileResult {
        fn new(
            path: &Path,
            line_num: usize,
            match_start: usize,
            match_end: usize,
            searched: Option<(DocumentId, i32)>,
        ) -> Self {
            Self {
                path: path.to_path_buf(),
                line_num,
                match_start,
                match_end,
                searched,
            }
        }
    }

    struct GlobalSearchConfig {
        smart_case: bool,
        file_picker_config: helix_view::editor::FilePickerConfig,
        style: PathStyleConfig,
    }

    let config = cx.editor.config();
    let config = GlobalSearchConfig {
        smart_case: config.search.smart_case,
        file_picker_config: config.file_picker.clone(),
        style: PathStyleConfig::new(&cx.editor.theme),
    };
    // Kept for the replace action; `config` moves into the picker.
    let smart_case = config.smart_case;

    let columns = [
        PickerColumn::new("path", |item: &FileResult, config: &GlobalSearchConfig| {
            let path = helix_stdx::path::get_relative_path(&item.path);
            config.style.stylize(Some(&path), Some(item.line_num))
        }),
        PickerColumn::hidden("contents"),
    ];

    let get_files = |query: &str,
                     editor: &mut Editor,
                     config: std::sync::Arc<GlobalSearchConfig>,
                     injector: &ui::picker::Injector<_, _>| {
        if query.is_empty() {
            return async { Ok(()) }.boxed();
        }

        let search_root = helix_stdx::env::current_working_dir();
        if !search_root.exists() {
            return async { Err(anyhow::anyhow!("Current working directory does not exist")) }
                .boxed();
        }

        let documents: Vec<_> = editor
            .documents()
            .map(|doc| {
                (
                    doc.path().map(ToOwned::to_owned),
                    doc.text().to_owned(),
                    (doc.id(), doc.version()),
                )
            })
            .collect();

        let matcher = match RegexMatcherBuilder::new()
            .case_smart(config.smart_case)
            .build(query)
        {
            Ok(matcher) => {
                // Clear any "Failed to compile regex" errors out of the statusline.
                editor.clear_status();
                matcher
            }
            Err(err) => {
                log::info!("Failed to compile search pattern in global search: {}", err);
                return async { Err(anyhow::anyhow!("Failed to compile regex")) }.boxed();
            }
        };

        let dedup_symlinks = config.file_picker_config.deduplicate_links;
        let absolute_root = search_root
            .canonicalize()
            .unwrap_or_else(|_| search_root.clone());

        let injector = injector.clone();
        async move {
            let searcher = SearcherBuilder::new()
                .binary_detection(BinaryDetection::quit(b'\x00'))
                .build();
            WalkBuilder::new(search_root)
                .hidden(config.file_picker_config.hidden)
                .parents(config.file_picker_config.parents)
                .ignore(config.file_picker_config.ignore)
                .follow_links(config.file_picker_config.follow_symlinks)
                .git_ignore(config.file_picker_config.git_ignore)
                .git_global(config.file_picker_config.git_global)
                .git_exclude(config.file_picker_config.git_exclude)
                .max_depth(config.file_picker_config.max_depth)
                .filter_entry(move |entry| {
                    filter_picker_entry(entry, &absolute_root, dedup_symlinks)
                })
                .add_custom_ignore_filename(helix_loader::config_dir().join("ignore"))
                .add_custom_ignore_filename(".helix/ignore")
                .build_parallel()
                .run(|| {
                    let mut searcher = searcher.clone();
                    let matcher = matcher.clone();
                    let injector = injector.clone();
                    let documents = &documents;
                    Box::new(move |entry: Result<DirEntry, ignore::Error>| -> WalkState {
                        let entry = match entry {
                            Ok(entry) => entry,
                            Err(_) => return WalkState::Continue,
                        };

                        if !entry.path().is_file() {
                            return WalkState::Continue;
                        }

                        let doc = documents.iter().find(|&(doc_path, _, _)| {
                            doc_path
                                .as_ref()
                                .is_some_and(|doc_path| doc_path == entry.path())
                        });
                        let searched = doc.map(|&(_, _, searched)| searched);

                        let mut stop = false;
                        let sink = sinks::Lossy(|line_num, line_content| {
                            let Some(match_range) = matcher
                                .find(line_content.as_bytes())
                                .map_err(|err| std::io::Error::other(err.to_string()))?
                            else {
                                return Ok(true);
                            };
                            stop = injector
                                .push(FileResult::new(
                                    entry.path(),
                                    line_num as usize - 1,
                                    chars_before(line_content, match_range.start()),
                                    chars_before(line_content, match_range.end()),
                                    searched,
                                ))
                                .is_err();

                            Ok(!stop)
                        });
                        let result = if let Some((_, doc, _)) = doc {
                            // there is already a buffer for this file
                            // search the buffer instead of the file because it's faster
                            // and captures new edits without requiring a save
                            if searcher.multi_line_with_matcher(&matcher) {
                                // in this case a continuous buffer is required
                                // convert the rope to a string
                                let text = doc.to_string();
                                searcher.search_slice(&matcher, text.as_bytes(), sink)
                            } else {
                                searcher.search_reader(
                                    &matcher,
                                    RopeReader::new(doc.slice(..)),
                                    sink,
                                )
                            }
                        } else {
                            searcher.search_path(&matcher, entry.path(), sink)
                        };

                        if let Err(err) = result {
                            log::error!("Global search error: {}, {}", entry.path().display(), err);
                        }
                        if stop {
                            WalkState::Quit
                        } else {
                            WalkState::Continue
                        }
                    })
                });
            Ok(())
        }
        .boxed()
    };

    let reg = cx.register.unwrap_or('/');
    cx.editor.registers.last_search_register = reg;

    let picker = Picker::new(
        columns,
        1, // contents
        [],
        config,
        move |cx,
              FileResult {
                  path,
                  line_num,
                  match_start,
                  match_end,
                  ..
              },
              action| {
            let doc = match cx.editor.open(path, action) {
                Ok(id) => doc_mut!(cx.editor, &id),
                Err(e) => {
                    cx.editor
                        .set_error(format!("Failed to open file '{}': {}", path.display(), e));
                    return;
                }
            };

            let line_num = *line_num;
            let view = view_mut!(cx.editor);
            let text = doc.text();
            if line_num >= text.len_lines() {
                cx.editor.set_error(
                    "The line you jumped to does not exist anymore because the file has changed.",
                );
                return;
            }
            let Some(selection) = selection_for_global_search_match(
                text.slice(..),
                line_num,
                *match_start,
                *match_end,
            ) else {
                cx.editor
                    .set_error("The match you jumped to does not exist anymore.");
                return;
            };

            doc.set_selection(view.id, selection);
            if action.align_view(view, doc.id()) {
                align_view(doc, view, Align::Center);
            }
        },
    )
    .with_preview(|_editor, FileResult { path, line_num, .. }| {
        Some((path.as_path().into(), Some((*line_num, *line_num))))
    })
    .with_replace(move |cx, query, replacement, scope| {
        let items = match scope {
            ui::picker::ReplaceScope::Selected(item) => vec![item],
            ui::picker::ReplaceScope::All(items) => items,
        };
        let mut targets: std::collections::BTreeMap<PathBuf, ReplaceTarget> = Default::default();
        for item in items {
            let target = targets
                .entry(item.path.clone())
                .or_insert_with(|| ReplaceTarget {
                    lines: Default::default(),
                    searched: Some(item.searched),
                });
            target.lines.insert(item.line_num);
            if target.searched != Some(item.searched) {
                // Results of two searches: the line numbers can't be trusted.
                target.searched = None;
            }
        }
        global_replace(cx, smart_case, query, replacement, targets);
    })
    .with_history_register(Some(reg))
    .with_dynamic_query(get_files, Some(275))
    .with_title("Global Search");

    // Re-run the search when files change while the picker is open.
    let watch = crate::fs_watch::FsWatch::workspace(&helix_stdx::env::current_working_dir());
    let picker = picker.with_live_refresh(
        move |_editor| watch.as_ref().map_or(0, |watch| watch.generation()),
        None,
        |item| format!("{}:{}", item.path.display(), item.line_num),
    );

    crate::ui::quickfix::show_from_command(cx, picker);
}

/// Replaces the matches in one line (without its line ending); `None`
/// when nothing matches. Also returns the number of matches.
fn replace_in_line(
    matcher: &grep_regex::RegexMatcher,
    line: &str,
    replacement: &str,
) -> Option<(String, usize)> {
    let (replaced, count) = replace_in_line_bytes(matcher, line.as_bytes(), replacement)?;
    String::from_utf8(replaced)
        .ok()
        .map(|replaced| (replaced, count))
}

/// [`replace_in_line`] for a line of a file on disk, which needn't be UTF-8.
fn replace_in_line_bytes(
    matcher: &grep_regex::RegexMatcher,
    haystack: &[u8],
    replacement: &str,
) -> Option<(Vec<u8>, usize)> {
    use grep_matcher::{Captures as _, Matcher as _};
    let mut count = 0;
    matcher
        .find_iter(haystack, |_| {
            count += 1;
            true
        })
        .ok()?;
    if count == 0 {
        return None;
    }
    let mut captures = matcher.new_captures().ok()?;
    let mut dst = Vec::with_capacity(haystack.len());
    matcher
        .replace_with_captures(haystack, &mut captures, &mut dst, |caps, dst| {
            caps.interpolate(
                |name| matcher.capture_index(name),
                haystack,
                replacement.as_bytes(),
                dst,
            );
            true
        })
        .ok()?;
    Some((dst, count))
}

/// Whether the line numbers found by a global search still point at the lines they were
/// found on. `open` is the file's buffer, if open: its id, version and whether it is modified.
fn replace_target_is_fresh(
    open: Option<(DocumentId, i32, bool)>,
    searched: Option<Option<(DocumentId, i32)>>,
) -> bool {
    match (open, searched) {
        // Searched in this buffer, and it hasn't changed since.
        (Some((id, version, _)), Some(Some(searched))) => searched == (id, version),
        // Searched on disk, and the buffer still holds what is on disk.
        (Some((_, _, modified)), Some(None)) => !modified,
        // Searched on disk and still not open.
        (None, Some(None)) => true,
        // Searched in a buffer that has since been closed (maybe without saving its
        // edits), or the results disagree.
        (None, Some(Some(_))) | (_, None) => false,
    }
}

/// The lines of one file a global replace changes.
struct ReplaceTarget {
    /// 0-indexed lines with a match.
    lines: std::collections::BTreeSet<usize>,
    /// Where the lines were found: `Some(Some((buffer, version)))` in an open buffer,
    /// `Some(None)` on disk, `None` when the results disagree.
    searched: Option<Option<(DocumentId, i32)>>,
}

/// Replaces matches of the global search `query` with `replacement` (regex
/// captures such as `$1` and `${name}` expand; `$$` is a literal dollar) on
/// the given 0-indexed lines of each file. Open buffers, including unsaved
/// edits, are changed in place as one undo step each; other files are
/// rewritten on disk by a background job, which reports the result when done.
/// A file whose text changed since it was searched (the line numbers would
/// point at other lines) is left alone and reported.
fn global_replace(
    cx: &mut compositor::Context,
    smart_case: bool,
    query: &str,
    replacement: &str,
    targets: std::collections::BTreeMap<PathBuf, ReplaceTarget>,
) {
    let matcher = match RegexMatcherBuilder::new()
        .case_smart(smart_case)
        .build(query)
    {
        Ok(matcher) => matcher,
        Err(err) => {
            cx.editor
                .set_error(format!("Failed to compile regex: {err}"));
            return;
        }
    };

    let view_id = view!(cx.editor).id;
    let mut total = 0usize;
    let mut changed_files = 0usize;
    let mut stale_files = 0usize;
    let mut disk_targets = Vec::new();

    for (path, ReplaceTarget { lines, searched }) in targets {
        let open = cx
            .editor
            .document_by_path(&path)
            .map(|doc| (doc.id(), doc.version(), doc.is_modified()));
        if !replace_target_is_fresh(open, searched) {
            stale_files += 1;
            continue;
        }
        let Some((doc_id, _, _)) = open else {
            disk_targets.push((path, lines));
            continue;
        };
        // Open buffer: edit it, so unsaved changes are kept and it is undoable.
        let doc = doc_mut!(cx.editor, &doc_id);
        doc.ensure_view_init(view_id);
        let text = doc.text().clone();
        let slice = text.slice(..);
        let mut changes = Vec::new();
        let mut file_matches = 0;
        for &line in &lines {
            if line >= text.len_lines() {
                continue;
            }
            let start = text.line_to_char(line);
            let end = helix_core::line_ending::line_end_char_index(&slice, line);
            let body: String = text.slice(start..end).into();
            if let Some((replaced, n)) = replace_in_line(&matcher, &body, replacement) {
                file_matches += n;
                if replaced != body {
                    changes.push((start, end, Some(replaced.into())));
                }
            }
        }
        if changes.is_empty() {
            continue;
        }
        let transaction = Transaction::change(doc.text(), changes.into_iter());
        doc.apply(&transaction, view_id);
        // (jumps keep their revision: mapped to the new text when used)
        doc.append_changes_to_history(view_mut!(cx.editor, view_id));
        total += file_matches;
        changed_files += 1;
    }

    let stale = (stale_files > 0).then(|| {
        format!("{stale_files} file(s) changed since the search and were skipped, replace again")
    });
    if disk_targets.is_empty() {
        report_global_replace(cx.editor, total, changed_files, stale);
        return;
    }

    // Files that are not open are read and written off the UI thread.
    let replacement = replacement.to_string();
    cx.jobs.callback(async move {
        let (disk_total, disk_files, failure) = tokio::task::spawn_blocking(move || {
            let mut total = 0usize;
            let mut changed_files = 0usize;
            let mut failure = None;
            for (path, lines) in disk_targets {
                // Bytes, not a `String`: files that aren't UTF-8 (Latin-1, say) are
                // replaced in too, and the rest of their bytes are kept as they are.
                let content = match std::fs::read(&path) {
                    Ok(content) => content,
                    Err(err) => {
                        failure.get_or_insert_with(|| format!("{}: {err}", path.display()));
                        continue;
                    }
                };
                let mut out = Vec::with_capacity(content.len());
                let mut file_matches = 0;
                for (index, raw) in content.split_inclusive(|&byte| byte == b'\n').enumerate() {
                    if lines.contains(&index) {
                        let (body, eol): (&[u8], &[u8]) = match raw.strip_suffix(b"\r\n") {
                            Some(body) => (body, b"\r\n"),
                            None => match raw.strip_suffix(b"\n") {
                                Some(body) => (body, b"\n"),
                                None => (raw, b""),
                            },
                        };
                        if let Some((replaced, n)) =
                            replace_in_line_bytes(&matcher, body, &replacement)
                        {
                            file_matches += n;
                            out.extend_from_slice(&replaced);
                            out.extend_from_slice(eol);
                            continue;
                        }
                    }
                    out.extend_from_slice(raw);
                }
                if out == content {
                    continue;
                }
                if let Err(err) = std::fs::write(&path, out) {
                    // Stop on the first write error; earlier files stay replaced.
                    failure.get_or_insert_with(|| format!("{}: {err}", path.display()));
                    break;
                }
                total += file_matches;
                changed_files += 1;
            }
            (total, changed_files, failure)
        })
        .await?;
        let failure = match (failure, stale) {
            (Some(failure), Some(stale)) => Some(format!("{failure}; {stale}")),
            (failure, stale) => failure.or(stale),
        };
        let call: job::Callback = job::Callback::Editor(Box::new(move |editor: &mut Editor| {
            report_global_replace(
                editor,
                total + disk_total,
                changed_files + disk_files,
                failure,
            )
        }));
        Ok(call)
    });
}

fn report_global_replace(
    editor: &mut Editor,
    total: usize,
    changed_files: usize,
    failure: Option<String>,
) {
    if let Some(failure) = failure {
        editor.set_error(format!(
            "Replaced {total} in {changed_files} file(s); failed: {failure}"
        ));
    } else if total == 0 {
        editor.set_status("Nothing to replace");
    } else {
        editor.set_status(format!(
            "Replaced {total} match{} in {changed_files} file{}",
            if total == 1 { "" } else { "es" },
            if changed_files == 1 { "" } else { "s" },
        ));
    }
}

/// The selection of the match a global search result stands for: the matched text rather than
/// the whole line, so the match can be changed right after the file is opened.
fn selection_for_global_search_match(
    text: RopeSlice,
    line_start: usize,
    match_start: usize,
    match_end: usize,
) -> Option<Selection> {
    if line_start >= text.len_lines() || match_start > match_end {
        return None;
    }

    let line_start_char = text.line_to_char(line_start);
    let start = line_start_char + match_start;
    let end = line_start_char + match_end;
    if end > text.len_chars() {
        return None;
    }

    Some(Selection::single(start, end))
}

/// The number of chars in `line` before byte `byte`.
fn chars_before(line: &str, byte: usize) -> usize {
    line.get(..byte)
        .map_or_else(|| line.chars().count(), |before| before.chars().count())
}

/// A line of the current buffer found by the buffer search pickers.
#[derive(Debug)]
struct BufferSearchLine {
    doc_id: DocumentId,
    line_num: usize,
}

/// The "line" column of the buffer search pickers: the 1-based line number, padded.
fn buffer_search_line_number_cell(line_num: usize, number_style: Style) -> Cell<'static> {
    let line_num = (line_num + 1).to_string();
    // files can never contain more than 99_999_999 lines
    // thus using maximum line length to be 8 for this formatter is valid
    let max_line_num_length: usize = 8;
    // whitespace padding to align results after the line number
    let padding = " ".repeat(max_line_num_length.saturating_sub(line_num.len()));
    Cell::from(Spans::from(vec![
        Span::styled(line_num, number_style),
        Span::raw(padding),
    ]))
}

/// Selects `line_num` of the buffer a buffer search picker searched.
fn buffer_search_jump(
    cx: &mut compositor::Context,
    doc_id: DocumentId,
    line_num: usize,
    action: Action,
) {
    if !cx.editor.documents.contains_key(&doc_id) {
        cx.editor.set_error("The searched buffer has been closed");
        return;
    }
    cx.editor.switch(doc_id, action);
    let (view, doc) = current!(cx.editor);
    let text = doc.text();
    if line_num >= text.len_lines() {
        cx.editor.set_error(
            "The line you jumped to does not exist anymore because the file has changed.",
        );
        return;
    }
    let start = text.line_to_char(line_num);
    let end = text.line_to_char((line_num + 1).min(text.len_lines()));

    doc.set_selection(view.id, Selection::single(start, end));
    if action.align_view(view, doc.id()) {
        align_view(doc, view, Align::Center);
    }
}

/// The preview of a buffer search result: the buffer itself, at the line.
fn buffer_search_preview(
    editor: &Editor,
    doc_id: DocumentId,
    line_num: usize,
) -> Option<ui::picker::FileLocation<'static>> {
    editor
        .documents
        .contains_key(&doc_id)
        .then_some((ui::picker::PathOrId::Id(doc_id), Some((line_num, line_num))))
}

/// Local grep search in buffer.
///
/// Searches the text of the current buffer (including unsaved edits, and buffers without a
/// file), not the working directory. Each query matches against a snapshot of the buffer taken
/// when the query runs; the search itself runs on a blocking thread.
fn local_search_grep(cx: &mut Context) {
    #[derive(Debug)]
    struct GrepResult {
        line: BufferSearchLine,
        line_content: String,
    }

    struct LocalSearchConfig {
        smart_case: bool,
        number_style: Style,
    }

    let editor_config = cx.editor.config();
    let config = LocalSearchConfig {
        smart_case: editor_config.search.smart_case,
        number_style: cx.editor.theme.get("constant.numeric.integer"),
    };

    let columns = [
        PickerColumn::new("line", |item: &GrepResult, config: &LocalSearchConfig| {
            buffer_search_line_number_cell(item.line.line_num, config.number_style)
        }),
        PickerColumn::new("", |item: &GrepResult, _config: &LocalSearchConfig| {
            Cell::from(Spans::from(vec![Span::raw(&item.line_content)]))
        }),
    ];

    let get_lines = |query: &str,
                     editor: &mut Editor,
                     config: std::sync::Arc<LocalSearchConfig>,
                     injector: &ui::picker::Injector<_, _>| {
        if query.is_empty() {
            return async { Ok(()) }.boxed();
        }

        let matcher = match RegexMatcherBuilder::new()
            .case_smart(config.smart_case)
            .build(query)
        {
            Ok(matcher) => {
                // Clear any "Failed to compile regex" errors out of the statusline.
                editor.clear_status();
                matcher
            }
            Err(err) => {
                log::info!("Failed to compile search pattern in buffer search: {}", err);
                return async { Err(anyhow::anyhow!("Failed to compile regex")) }.boxed();
            }
        };

        // Only the current document is searched. Cloning a rope is cheap.
        let doc = doc!(editor);
        let doc_id = doc.id();
        let text = doc.text().clone();

        let injector = injector.clone();
        async move {
            tokio::task::spawn_blocking(move || {
                // Maximum line length of the content displayed within the result picker.
                // TODO: Expose this setting to the user so they can control it.
                const RESULT_LINE_LENGTH: usize = 80;

                let mut searcher = SearcherBuilder::new()
                    .binary_detection(BinaryDetection::none())
                    .build();
                let sink = sinks::Lossy(|line_num, line_content: &str| {
                    let line_content = line_content.trim_end_matches(['\r', '\n']);
                    // Cut on a char boundary: the line may hold multibyte text.
                    let shown = match line_content.char_indices().nth(RESULT_LINE_LENGTH) {
                        Some((end, _)) => &line_content[..end],
                        None => line_content,
                    };
                    let pushed = injector.push(GrepResult {
                        line: BufferSearchLine {
                            doc_id,
                            line_num: line_num as usize - 1,
                        },
                        line_content: shown.to_string(),
                    });
                    Ok(pushed.is_ok())
                });
                let result = if searcher.multi_line_with_matcher(&matcher) {
                    // in this case a continuous buffer is required
                    let text = text.to_string();
                    searcher.search_slice(&matcher, text.as_bytes(), sink)
                } else {
                    searcher.search_reader(&matcher, RopeReader::new(text.slice(..)), sink)
                };
                if let Err(err) = result {
                    log::error!("Buffer search error: {err}");
                }
            })
            .await?;
            Ok(())
        }
        .boxed()
    };

    let reg = cx.register.unwrap_or('/');
    cx.editor.registers.last_search_register = reg;

    let picker = Picker::new(
        columns,
        1, // contents
        [],
        config,
        move |cx, GrepResult { line, .. }, action| {
            buffer_search_jump(cx, line.doc_id, line.line_num, action)
        },
    )
    .with_preview(|editor, GrepResult { line, .. }| {
        buffer_search_preview(editor, line.doc_id, line.line_num)
    })
    .with_history_register(Some(reg))
    .with_dynamic_query(get_lines, Some(275))
    .with_title("Buffer Search");
    crate::ui::quickfix::show_from_command(cx, picker);
}

/// Fuzzy search over the lines of the current buffer.
///
/// The lines come from the buffer's text (including unsaved edits, and buffers without a
/// file), not from the file on disk. They are added to the picker on a blocking thread, so a
/// big buffer neither blocks the UI nor gets cut short.
fn local_search_fuzzy(cx: &mut Context) {
    struct LocalSearchData {
        // A snapshot of the buffer; cloning a rope is cheap.
        text: Rope,
        number_style: Style,
    }

    let doc = doc!(cx.editor);
    let doc_id = doc.id();
    let text = doc.text().clone();

    let config = LocalSearchData {
        number_style: cx.editor.theme.get("constant.numeric.integer"),
        text: text.clone(),
    };

    let columns = [
        PickerColumn::new(
            "line",
            |item: &BufferSearchLine, config: &LocalSearchData| {
                buffer_search_line_number_cell(item.line_num, config.number_style)
            },
        ),
        PickerColumn::new("", |item: &BufferSearchLine, config: &LocalSearchData| {
            let text = config.text.slice(..);
            let start = text.line_to_char(item.line_num);
            let end = line_end_char_index(&text, item.line_num);
            Cell::from(Spans::from(vec![Span::raw(String::from(
                text.slice(start..end),
            ))]))
        }),
    ];

    let reg = cx.register.unwrap_or('/');
    cx.editor.registers.last_search_register = reg;

    let picker = Picker::new(
        columns,
        1, // contents
        [],
        config,
        move |cx, line: &BufferSearchLine, action| {
            buffer_search_jump(cx, line.doc_id, line.line_num, action)
        },
    )
    .with_preview(|editor, line: &BufferSearchLine| {
        buffer_search_preview(editor, line.doc_id, line.line_num)
    })
    .with_history_register(Some(reg))
    .with_title("Buffer Search");

    let injector = picker.injector();
    tokio::task::spawn_blocking(move || {
        for (line_num, line) in text.lines().enumerate() {
            if line.chars().all(char::is_whitespace) {
                continue;
            }
            if injector
                .push(BufferSearchLine { doc_id, line_num })
                .is_err()
            {
                // The picker was closed.
                break;
            }
        }
    });

    cx.push_layer(Box::new(overlaid(
        picker,
        cx.editor.config().fullscreen_overlay,
    )));
}

enum Extend {
    Above,
    Below,
}

fn extend_line(cx: &mut Context) {
    let (view, doc) = current_ref!(cx.editor);
    let extend = match doc.selection(view.id).primary().direction() {
        Direction::Forward => Extend::Below,
        Direction::Backward => Extend::Above,
    };
    extend_line_impl(cx, extend);
}

fn extend_line_below(cx: &mut Context) {
    extend_line_impl(cx, Extend::Below);
}

fn extend_line_above(cx: &mut Context) {
    extend_line_impl(cx, Extend::Above);
}
fn extend_line_impl(cx: &mut Context, extend: Extend) {
    let count = cx.count();
    let (view, doc) = current!(cx.editor);
    let annotations = view.fold_annotations(doc);

    let text = doc.text();
    let selection = doc.selection(view.id).clone().transform(|range| {
        let (start_line, end_line) = range.line_range(text.slice(..));

        let start = text.line_to_char(start_line);
        let end = text.line_to_char(
            (end_line + 1) // newline of end_line
                .min(text.len_lines()),
        );

        // extend to previous/next line if current line is selected
        let (anchor, head) = if range.from() == start && range.to() == end {
            match extend {
                Extend::Above => (
                    end,
                    text.line_to_char(text.slice(..).nth_prev_folded_line(
                        &annotations,
                        start_line,
                        count,
                    )),
                ),
                Extend::Below => (
                    start,
                    text.line_to_char({
                        let mut idx =
                            text.slice(..)
                                .nth_next_folded_line(&annotations, end_line, count);
                        if idx < text.len_lines() {
                            idx += 1;
                        }
                        idx
                    }),
                ),
            }
        } else {
            match extend {
                Extend::Above => (
                    end,
                    text.line_to_char(text.slice(..).nth_prev_folded_line(
                        &annotations,
                        start_line,
                        count - 1,
                    )),
                ),
                Extend::Below => (
                    start,
                    text.line_to_char({
                        let mut idx =
                            text.slice(..)
                                .nth_next_folded_line(&annotations, end_line, count - 1);
                        if idx < text.len_lines() {
                            idx += 1;
                        }
                        idx
                    }),
                ),
            }
        };

        Range::new(anchor, head)
    });

    doc.set_selection(view.id, selection);
}
fn select_line_below(cx: &mut Context) {
    select_line_impl(cx, Extend::Below);
}
fn select_line_above(cx: &mut Context) {
    select_line_impl(cx, Extend::Above);
}
fn select_line_impl(cx: &mut Context, extend: Extend) {
    let mut count = cx.count();
    let (view, doc) = current!(cx.editor);
    let text = doc.text();
    let saturating_add = |a: usize, b: usize| (a + b).min(text.len_lines());
    let selection = doc.selection(view.id).clone().transform(|range| {
        let (start_line, end_line) = range.line_range(text.slice(..));
        let start = text.line_to_char(start_line);
        let end = text.line_to_char(saturating_add(end_line, 1));
        let direction = range.direction();

        // Extending to line bounds is counted as one step
        if range.from() != start || range.to() != end {
            count = count.saturating_sub(1)
        }
        let (anchor_line, head_line) = match (&extend, direction) {
            (Extend::Above, Direction::Forward) => (start_line, end_line.saturating_sub(count)),
            (Extend::Above, Direction::Backward) => (end_line, start_line.saturating_sub(count)),
            (Extend::Below, Direction::Forward) => (start_line, saturating_add(end_line, count)),
            (Extend::Below, Direction::Backward) => (end_line, saturating_add(start_line, count)),
        };
        let (anchor, head) = match anchor_line.cmp(&head_line) {
            Ordering::Less => (
                text.line_to_char(anchor_line),
                text.line_to_char(saturating_add(head_line, 1)),
            ),
            Ordering::Equal => match extend {
                Extend::Above => (
                    text.line_to_char(saturating_add(anchor_line, 1)),
                    text.line_to_char(head_line),
                ),
                Extend::Below => (
                    text.line_to_char(head_line),
                    text.line_to_char(saturating_add(anchor_line, 1)),
                ),
            },

            Ordering::Greater => (
                text.line_to_char(saturating_add(anchor_line, 1)),
                text.line_to_char(head_line),
            ),
        };
        Range::new(anchor, head)
    });

    doc.set_selection(view.id, selection);
}

fn extend_to_line_bounds(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);

    doc.set_selection(
        view.id,
        doc.selection(view.id).clone().transform(|range| {
            let text = doc.text();

            let (start_line, end_line) = range.line_range(text.slice(..));
            let start = text.line_to_char(start_line);
            let end = text.line_to_char((end_line + 1).min(text.len_lines()));

            Range::new(start, end).with_direction(range.direction())
        }),
    );
}

fn shrink_to_line_bounds(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);

    doc.set_selection(
        view.id,
        doc.selection(view.id).clone().transform(|range| {
            let text = doc.text();

            let (start_line, end_line) = range.line_range(text.slice(..));

            // Do nothing if the selection is within one line to prevent
            // conditional logic for the behavior of this command
            if start_line == end_line {
                return range;
            }

            let mut start = text.line_to_char(start_line);

            // line_to_char gives us the start position of the line, so
            // we need to get the start position of the next line. In
            // the editor, this will correspond to the cursor being on
            // the EOL whitespace character, which is what we want.
            let mut end = text.line_to_char((end_line + 1).min(text.len_lines()));

            if start != range.from() {
                start = text.line_to_char((start_line + 1).min(text.len_lines()));
            }

            if end != range.to() {
                end = text.line_to_char(end_line);
            }

            Range::new(start, end).with_direction(range.direction())
        }),
    );
}

enum Operation {
    Delete,
    Change,
}

fn selection_is_linewise(selection: &Selection, text: &Rope) -> bool {
    selection.ranges().iter().all(|range| {
        let text = text.slice(..);
        if range.slice(text).len_lines() < 2 {
            return false;
        }
        // If the start of the selection is at the start of a line and the end at the end of a line.
        let (start_line, end_line) = range.line_range(text);
        let start = text.line_to_char(start_line);
        let end = text.line_to_char((end_line + 1).min(text.len_lines()));
        start == range.from() && end == range.to()
    })
}

enum YankAction {
    Yank,
    NoYank,
}

fn delete_selection_impl(cx: &mut Context, op: Operation, yank: YankAction) {
    let (view, doc) = current!(cx.editor);

    let selection = doc.selection(view.id);
    let only_whole_lines = selection_is_linewise(selection, doc.text());

    if cx.register != Some('_') && matches!(yank, YankAction::Yank) {
        // yank the selection
        let text = doc.text().slice(..);
        let values: Vec<String> = selection.fragments(text).map(Cow::into_owned).collect();
        let reg_name = cx
            .register
            .unwrap_or_else(|| cx.editor.config.load().default_yank_register);
        persist_clipboard(&cx.editor.config.load(), cx.jobs, reg_name, &values);
        if let Err(err) = cx.editor.registers.write(reg_name, values) {
            cx.editor.set_error(err.to_string());
            return;
        }
    }

    // delete the selection
    let transaction =
        Transaction::delete_by_selection(doc.text(), selection, |range| (range.from(), range.to()));
    doc.apply(&transaction, view.id);

    match op {
        Operation::Delete => {
            // exit select mode, if currently in select mode
            exit_select_mode(cx);
        }
        Operation::Change => {
            if only_whole_lines {
                open(cx, Open::Above, CommentContinuation::Disabled);
            } else {
                enter_insert_mode(cx);
            }
        }
    }
}

#[inline]
fn delete_by_selection_insert_mode(
    cx: &mut Context,
    mut f: impl FnMut(RopeSlice, &Range) -> Deletion,
    direction: Direction,
) {
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let mut selection = SmallVec::new();
    let mut insert_newline = false;
    let text_len = text.len_chars();
    let mut transaction =
        Transaction::delete_by_selection(doc.text(), doc.selection(view.id), |range| {
            let (start, end) = f(text, range);
            if direction == Direction::Forward {
                let mut range = *range;
                if range.head > range.anchor {
                    insert_newline |= end == text_len;
                    // move the cursor to the right so that the selection
                    // doesn't shrink when deleting forward (so the text appears to
                    // move to  left)
                    // += 1 is enough here as the range is normalized to grapheme boundaries
                    // later anyway
                    range.head += 1;
                }
                selection.push(range);
            }
            (start, end)
        });

    // in case we delete the last character and the cursor would be moved to the EOF char
    // insert a newline, just like when entering append mode
    if insert_newline {
        transaction = transaction.insert_at_eof(doc.line_ending.as_str().into());
    }

    if direction == Direction::Forward {
        doc.set_selection(
            view.id,
            Selection::new(selection, doc.selection(view.id).primary_index()),
        );
    }
    doc.apply(&transaction, view.id);
}

fn delete_selection(cx: &mut Context) {
    delete_selection_impl(cx, Operation::Delete, YankAction::Yank);
}

fn delete_selection_noyank(cx: &mut Context) {
    delete_selection_impl(cx, Operation::Delete, YankAction::NoYank);
}

fn change_selection(cx: &mut Context) {
    delete_selection_impl(cx, Operation::Change, YankAction::Yank);
}

fn change_selection_noyank(cx: &mut Context) {
    delete_selection_impl(cx, Operation::Change, YankAction::NoYank);
}

fn collapse_selection(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);

    let selection = doc.selection(view.id).clone().transform(|range| {
        let pos = range.cursor(text);
        Range::new(pos, pos)
    });
    doc.set_selection(view.id, selection);
}

fn flip_selections(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);

    let selection = doc
        .selection(view.id)
        .clone()
        .transform(|range| range.flip());
    doc.set_selection(view.id, selection);
}

fn ensure_selections_forward(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);

    let selection = doc
        .selection(view.id)
        .clone()
        .transform(|r| r.with_direction(Direction::Forward));

    doc.set_selection(view.id, selection);
}

fn enter_insert_mode(cx: &mut Context) {
    cx.editor.mode = Mode::Insert;
}

// inserts at the start of each selection
fn insert_mode(cx: &mut Context) {
    enter_insert_mode(cx);
    let (view, doc) = current!(cx.editor);

    log::trace!(
        "entering insert mode with sel: {:?}, text: {:?}",
        doc.selection(view.id),
        doc.text().to_string()
    );

    let selection = doc
        .selection(view.id)
        .clone()
        .transform(|range| Range::new(range.to(), range.from()));

    doc.set_selection(view.id, selection);
}

// inserts at the end of each selection
fn append_mode(cx: &mut Context) {
    enter_insert_mode(cx);
    let (view, doc) = current!(cx.editor);
    doc.restore_cursor = true;
    let text = doc.text().slice(..);

    // Make sure there's room at the end of the document if the last
    // selection butts up against it.
    let end = text.len_chars();
    let last_range = doc
        .selection(view.id)
        .iter()
        .last()
        .expect("selection should always have at least one range");
    if !last_range.is_empty() && last_range.to() == end {
        let transaction = Transaction::change(
            doc.text(),
            [(end, end, Some(doc.line_ending.as_str().into()))].into_iter(),
        );
        doc.apply(&transaction, view.id);
    }

    let selection = doc.selection(view.id).clone().transform(|range| {
        Range::new(
            range.from(),
            graphemes::next_grapheme_boundary(doc.text().slice(..), range.to()),
        )
    });
    doc.set_selection(view.id, selection);
}

fn file_picker(cx: &mut Context) {
    let root = find_workspace().0;
    if !root.exists() {
        cx.editor.set_error("Workspace directory does not exist");
        return;
    }
    let picker = ui::file_picker(cx.editor, root);
    if cx.editor.config().file_picker.hide_preview {
        cx.push_layer(Box::new(ui::overlay::overlaid_list(picker)));
    } else {
        cx.push_layer(Box::new(overlaid(
            picker,
            cx.editor.config().fullscreen_overlay,
        )));
    }
}

fn recent_picker(cx: &mut Context) {
    let root = find_workspace().0;
    let picker = ui::recent_picker(cx.editor, root);
    cx.push_layer(Box::new(overlaid(
        picker,
        cx.editor.config().fullscreen_overlay,
    )));
}

fn file_picker_in_current_buffer_directory(cx: &mut Context) {
    let doc_dir = doc!(cx.editor)
        .path()
        .and_then(|path| path.parent().map(|path| path.to_path_buf()));

    let path = match doc_dir {
        Some(path) => path,
        None => {
            let cwd = helix_stdx::env::current_working_dir();
            if !cwd.exists() {
                cx.editor.set_error(
                    "Current buffer has no parent and current working directory does not exist",
                );
                return;
            }
            cx.editor.set_error(
                "Current buffer has no parent, opening file picker in current working directory",
            );
            cwd
        }
    };

    let picker = ui::file_picker(cx.editor, path);
    cx.push_layer(Box::new(overlaid(
        picker,
        cx.editor.config().fullscreen_overlay,
    )));
}

fn file_picker_in_current_directory(cx: &mut Context) {
    let cwd = helix_stdx::env::current_working_dir();
    if !cwd.exists() {
        cx.editor
            .set_error("Current working directory does not exist");
        return;
    }
    let picker = ui::file_picker(cx.editor, cwd);
    cx.push_layer(Box::new(overlaid(
        picker,
        cx.editor.config().fullscreen_overlay,
    )));
}

/// Shows the explorer on the side the config sets (`[editor.explorer] side`: `left`,
/// `right` or `floating`), read when it opens, or hides it. A floating window opened with
/// `explorer_float` is swapped for the configured side instead of being hidden.
pub fn explorer(cx: &mut Context) {
    let configured = cx.editor.config().explorer.side;
    let panel = &mut cx.editor.explorer_panel;
    if !panel.visible {
        // Hidden: show it where the config says, and take focus.
        panel.visible = true;
        panel.focused = true;
        panel.floating = false;
        // A floating window opens centered at its configured size.
        panel.floating_geometry = None;
        explorer_install_layer(cx);
    } else if panel.floating && configured != helix_view::explorer::ExplorerSide::Floating {
        // A float of `explorer_float` is up: show the configured side in its place.
        panel.floating = false;
        panel.focused = true;
    } else {
        // Open: hide it, whether the tree or the editor has the keyboard.
        // Use `explorer_focus` (`C-h`) to move back to the tree instead.
        panel.hide();
    }
}

/// Shows the explorer as a floating window, whatever side the config sets, or hides it
/// when it is one. Closing it leaves no trace: `explorer` opens the configured side again.
pub fn explorer_float(cx: &mut Context) {
    let floating = cx.editor.explorer_side() == helix_view::explorer::ExplorerSide::Floating;
    let panel = &mut cx.editor.explorer_panel;
    if panel.visible && floating {
        panel.hide();
    } else {
        panel.visible = true;
        panel.focused = true;
        panel.floating = true;
        // Every floating window opens centered at its configured size.
        panel.floating_geometry = None;
        explorer_install_layer(cx);
    }
}

pub fn explorer_focus(cx: &mut Context) {
    // Move keyboard focus to the tree (from the code or the quickfix panel), opening the
    // panel if it was hidden. The same whatever side it is on.
    cx.editor.explorer_panel.visible = true;
    cx.editor.explorer_panel.focused = true;
    cx.editor.quickfix_panel.focused = false;
    explorer_install_layer(cx);
}

/// Hands keyboard focus to the buffer area, from the explorer tree or the quickfix panel.
/// The panels stay visible; this only changes where keys go.
pub fn explorer_blur(cx: &mut Context) {
    cx.editor.explorer_panel.focused = false;
    cx.editor.quickfix_panel.focused = false;
}

pub fn explorer_refresh(cx: &mut Context) {
    cx.editor.explorer_panel.visible = true;
    explorer_install_layer(cx);
    explorer_refresh_job(cx, None);
}

pub fn explorer_reveal(cx: &mut Context) {
    if helix_view::doc!(cx.editor).path().is_none() {
        cx.editor.set_error("Current buffer has no file");
        return;
    }

    cx.editor.explorer_panel.visible = true;
    cx.editor.explorer_panel.focused = true;
    explorer_install_layer(cx);

    cx.jobs.callback(Box::pin(async move {
        let call: Callback = Callback::EditorCompositor(Box::new(|editor, compositor| {
            if !editor.explorer_panel.visible {
                return;
            }
            if let Some(explorer) =
                compositor.find_id::<ui::explorer::Explorer>(ui::explorer::EXPLORER_ID)
            {
                if !explorer.reveal_document(editor) {
                    editor.set_error(format!(
                        "File is not inside the explorer root {:?}",
                        explorer.root()
                    ));
                }
            }
        }));
        Ok(call)
    }));
}

/// The commands of the explorer's own actions (`[keys.explorer]`): each runs its action on the
/// explorer, from anywhere, showing the explorer and giving it the keyboard first.
macro_rules! explorer_action_commands {
    ($($name:ident),* $(,)?) => {
        $(
            fn $name(cx: &mut Context) {
                explorer_action(cx, stringify!($name));
            }
        )*
    };
}
explorer_action_commands!(
    explorer_open,
    explorer_open_vsplit,
    explorer_open_hsplit,
    explorer_collapse,
    explorer_parent_folder,
    explorer_first_row,
    explorer_last_row,
    explorer_filter,
    explorer_toggle_hidden,
    explorer_create,
    explorer_create_folder,
    explorer_rename,
    explorer_delete,
    explorer_cut,
    explorer_copy,
    explorer_paste,
    explorer_toggle_mark,
    explorer_mark_range,
    explorer_unmark_all,
    explorer_close,
    explorer_leave
);

fn explorer_action(cx: &mut Context, action: &'static str) {
    // (the explorer hides itself: nothing to show first)
    if action == "explorer_close" {
        cx.editor.explorer_panel.hide();
        return;
    }
    cx.editor.explorer_panel.visible = true;
    cx.editor.explorer_panel.focused = true;
    cx.editor.quickfix_panel.focused = false;
    cx.callback.push(Box::new(move |compositor, cx| {
        if !install_explorer(cx.editor, compositor) {
            return;
        }
        let Some(explorer) =
            compositor.find_id::<ui::explorer::Explorer>(ui::explorer::EXPLORER_ID)
        else {
            return;
        };
        // a prompt or a confirmation box of the action
        if let Some(crate::compositor::EventResult::Consumed(Some(callback))) =
            explorer.run_action(action, cx)
        {
            callback(compositor, cx);
        }
    }));
}

/// Enqueues a full tree reload once the compositor is reachable.
/// Refreshes the explorer tree from disk when the panel is showing, used by
/// `:reload` and `:reload-all`. Unlike `explorer_refresh` this never opens a
/// hidden panel, and it leaves the status line alone so the reload's own
/// message is not replaced.
pub(crate) fn explorer_refresh_if_visible(editor: &Editor, jobs: &mut Jobs) {
    if !editor.explorer_panel.visible {
        return;
    }
    jobs.callback(Box::pin(async move {
        let call: Callback = Callback::EditorCompositor(Box::new(|editor, compositor| {
            if let Some(explorer) =
                compositor.find_id::<ui::explorer::Explorer>(ui::explorer::EXPLORER_ID)
            {
                explorer.refresh_keep(editor, None);
            }
        }));
        Ok(call)
    }));
}

fn explorer_refresh_job(cx: &mut Context, keep: Option<std::path::PathBuf>) {
    cx.jobs.callback(Box::pin(async move {
        let call: Callback = Callback::EditorCompositor(Box::new(move |editor, compositor| {
            if let Some(explorer) =
                compositor.find_id::<ui::explorer::Explorer>(ui::explorer::EXPLORER_ID)
            {
                explorer.refresh_keep(editor, keep);
                editor.set_status("Explorer refreshed");
            }
        }));
        Ok(call)
    }));
}

/// Shows the panel pinned on `side` (and records the override). Any floating
/// window is replaced by the pinned panel.
/// Installs the explorer layer (building the tree on first use). The layer
/// is never removed again: toggling only flips `explorer_panel.visible`, so
/// hide/show stays cheap and stateful.
fn explorer_install_layer(cx: &mut Context) {
    cx.jobs.callback(Box::pin(async move {
        let call: Callback = Callback::EditorCompositor(Box::new(|editor, compositor| {
            install_explorer(editor, compositor);
        }));
        Ok(call)
    }));
}

/// Pushes the explorer's layer when it is shown and not there yet (building the tree); whether
/// it is there now.
fn install_explorer(editor: &mut Editor, compositor: &mut crate::compositor::Compositor) -> bool {
    if !editor.explorer_panel.visible {
        return false;
    }
    if compositor
        .find_id::<ui::explorer::Explorer>(ui::explorer::EXPLORER_ID)
        .is_some()
    {
        return true;
    }

    let root = find_workspace().0;
    if !root.exists() {
        editor.set_error("Workspace directory does not exist");
        editor.explorer_panel.hide();
        return false;
    }

    match ui::explorer::Explorer::new(&root, editor) {
        Ok(explorer) => compositor.push(Box::new(explorer)),
        Err(err) => {
            editor.set_error(format!("Failed to open explorer: {err}"));
            editor.explorer_panel.hide();
            return false;
        }
    }

    // Best-effort reveal of the current file.
    if editor.config().explorer.auto_reveal && helix_view::doc!(editor).path().is_some() {
        if let Some(explorer) =
            compositor.find_id::<ui::explorer::Explorer>(ui::explorer::EXPLORER_ID)
        {
            explorer.reveal_document(editor);
        }
    }
    true
}

fn file_explorer(cx: &mut Context) {
    let root = find_workspace().0;
    if !root.exists() {
        cx.editor.set_error("Workspace directory does not exist");
        return;
    }

    if let Ok(picker) = ui::file_explorer(None, root, cx.editor) {
        cx.push_layer(Box::new(overlaid(
            picker,
            cx.editor.config().fullscreen_overlay,
        )));
    }
}

fn file_explorer_in_current_buffer_directory(cx: &mut Context) {
    let doc_dir = doc!(cx.editor)
        .path()
        .and_then(|path| path.parent().map(|path| path.to_path_buf()));

    let path = match doc_dir {
        Some(path) => path,
        None => {
            let cwd = helix_stdx::env::current_working_dir();
            if !cwd.exists() {
                cx.editor.set_error(
                    "Current buffer has no parent and current working directory does not exist",
                );
                return;
            }
            cx.editor.set_error(
                "Current buffer has no parent, opening file explorer in current working directory",
            );
            cwd
        }
    };

    if let Ok(picker) = ui::file_explorer(None, path, cx.editor) {
        cx.push_layer(Box::new(overlaid(
            picker,
            cx.editor.config().fullscreen_overlay,
        )));
    }
}

fn file_explorer_in_current_directory(cx: &mut Context) {
    let cwd = helix_stdx::env::current_working_dir();
    if !cwd.exists() {
        cx.editor
            .set_error("Current working directory does not exist");
        return;
    }

    if let Ok(picker) = ui::file_explorer(None, cwd, cx.editor) {
        cx.push_layer(Box::new(overlaid(
            picker,
            cx.editor.config().fullscreen_overlay,
        )));
    }
}

struct PathStyleConfig {
    directory_style: Style,
    number_style: Style,
    colon_style: Style,
}

impl PathStyleConfig {
    fn new(theme: &helix_view::Theme) -> Self {
        Self {
            directory_style: theme.get("ui.text.directory"),
            number_style: theme.get("constant.numeric.integer"),
            colon_style: theme.get("punctuation"),
        }
    }

    fn stylize<'a>(&self, path: Option<&Path>, line: Option<usize>) -> Cell<'a> {
        let mut spans = Vec::new();
        if let Some(path) = path {
            let directories = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| format!("{}{}", p.display(), std::path::MAIN_SEPARATOR))
                .unwrap_or_default();
            spans.push(Span::styled(directories, self.directory_style));
        }
        let filename: String = path.as_ref().map_or(SCRATCH_BUFFER_NAME.into(), |path| {
            path.file_name()
                .expect("all document names are normalized (can't end in `..`)")
                .to_string_lossy()
                .to_string()
        });
        spans.push(Span::raw(filename));
        if let Some(line) = line {
            spans.extend([
                Span::styled(":", self.colon_style),
                Span::styled((line + 1).to_string(), self.number_style),
            ]);
        }

        Cell::from(Spans::from(spans))
    }
}

fn buffer_picker(cx: &mut Context) {
    struct BufferMeta<'a> {
        id: DocumentId,
        path: Option<Cow<'a, Path>>,
        is_modified: bool,
        is_current: bool,
        focused_at: std::time::Instant,
    }

    fn new_meta(doc: &Document, current: DocumentId) -> BufferMeta<'static> {
        BufferMeta {
            id: doc.id(),
            path: doc
                .path()
                .map(ToOwned::to_owned)
                .map(helix_stdx::path::get_relative_path),
            is_modified: doc.is_modified(),
            is_current: doc.id() == current,
            focused_at: doc.focused_at,
        }
    }

    // Most recently used buffers first.
    fn buffer_items(editor: &Editor) -> Vec<BufferMeta<'static>> {
        let current = view!(editor).doc;
        // the buffers of the bufferline: the tab page's with `[editor.bufferline] scope = "tab"`
        let mut items = editor
            .bufferline_documents()
            .map(|doc| new_meta(doc, current))
            .collect::<Vec<_>>();
        items.sort_unstable_by_key(|item| std::cmp::Reverse(item.focused_at));
        items
    }

    let items = buffer_items(cx.editor);

    let columns = [
        PickerColumn::new("id", |meta: &BufferMeta, _| meta.id.to_string().into()),
        PickerColumn::new("flags", |meta: &BufferMeta, _| {
            let mut flags = String::new();
            if meta.is_modified {
                flags.push('+');
            }
            if meta.is_current {
                flags.push('*');
            }
            flags.into()
        }),
        PickerColumn::new("path", |meta: &BufferMeta, _| {
            let path = meta
                .path
                .as_deref()
                .map(helix_stdx::path::get_relative_path);

            let name = path
                .as_deref()
                .and_then(Path::to_str)
                .unwrap_or(SCRATCH_BUFFER_NAME);
            let icons = ICONS.load();

            let mut spans = Vec::with_capacity(2);

            if let Some(icon) = icons.mime().get(path.as_deref(), None) {
                if let Some(color) = icon.color() {
                    spans.push(Span::styled(
                        format!("{}  ", icon.glyph()),
                        Style::default().fg(color),
                    ));
                } else {
                    spans.push(Span::raw(format!("{}  ", icon.glyph())));
                }
            }

            spans.push(Span::raw(name.to_string()));

            Spans::from(spans).into()
        }),
    ];

    let initial_cursor = if cx
        .editor
        .config()
        .buffer_picker
        .start_position
        .is_previous()
        && !items.is_empty()
    {
        1
    } else {
        0
    };

    let picker = Picker::new(columns, 2, items, (), |cx, meta, action| {
        cx.editor.switch(meta.id, action);
    })
    .with_cursor(initial_cursor)
    .with_preview(|editor, meta| {
        let doc = &editor.documents.get(&meta.id)?;
        let lines = doc.selections().values().next().map(|selection| {
            let cursor_line = selection.primary().cursor_line(doc.text().slice(..));
            (cursor_line, cursor_line)
        });
        Some((meta.id.into(), lines))
    })
    .with_title("Buffers")
    .with_live_refresh(
        |editor| {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            for doc in editor.documents.values() {
                (doc.id(), doc.path(), doc.is_modified()).hash(&mut hasher);
            }
            view!(editor).doc.hash(&mut hasher);
            hasher.finish()
        },
        Some(Box::new(|editor, injector| {
            for item in buffer_items(editor) {
                if injector.push(item).is_err() {
                    break;
                }
            }
        })),
        |meta| meta.id.to_string(),
    );
    cx.push_layer(Box::new(overlaid(
        picker,
        cx.editor.config().fullscreen_overlay,
    )));
}

fn jumplist_picker(cx: &mut Context) {
    struct JumpMeta<'a> {
        id: DocumentId,
        path: Option<Cow<'a, Path>>,
        selection: Selection,
        text: String,
        is_current: bool,
    }

    let new_meta = |view: &View, jump: &Jump| {
        let doc_id = jump.doc_id;
        let doc = doc!(cx.editor, &doc_id);
        let selection = jump.selection(doc);
        let text = doc.text().slice(..);
        let contents = selection
            .fragments(text)
            .map(Cow::into_owned)
            .collect::<Vec<_>>()
            .join(" ");
        JumpMeta {
            id: doc_id,
            path: doc
                .path()
                .map(ToOwned::to_owned)
                .map(helix_stdx::path::get_relative_path),
            selection,
            text: contents,
            is_current: view.doc == doc_id,
        }
    };

    let columns = [
        ui::PickerColumn::new("id", |item: &JumpMeta, _| item.id.to_string().into()),
        ui::PickerColumn::new("path", |item: &JumpMeta, _| {
            let path = item
                .path
                .as_deref()
                .map(helix_stdx::path::get_relative_path);

            let name = path
                .as_deref()
                .and_then(Path::to_str)
                .unwrap_or(SCRATCH_BUFFER_NAME);
            let icons = ICONS.load();

            let mut spans = Vec::with_capacity(2);

            if let Some(icon) = icons.mime().get(path.as_deref(), None) {
                if let Some(color) = icon.color() {
                    spans.push(Span::styled(
                        format!("{}  ", icon.glyph()),
                        Style::default().fg(color),
                    ));
                } else {
                    spans.push(Span::raw(format!("{}  ", icon.glyph())));
                }
            }

            spans.push(Span::raw(name.to_string()));

            Spans::from(spans).into()
        }),
        ui::PickerColumn::new("flags", |item: &JumpMeta, _| {
            let mut flags = Vec::new();
            if item.is_current {
                flags.push("*");
            }

            if flags.is_empty() {
                "".into()
            } else {
                format!(" ({})", flags.join("")).into()
            }
        }),
        ui::PickerColumn::new("contents", |item: &JumpMeta, _| item.text.as_str().into()),
    ];

    let picker = Picker::new(
        columns,
        1, // path
        cx.editor
            .tree
            .views()
            .flat_map(|(view, _)| view.jumps.iter().rev().map(|jump| new_meta(view, jump))),
        PathStyleConfig::new(&cx.editor.theme),
        |cx, meta, action| {
            cx.editor.switch(meta.id, action);
            let config = cx.editor.config();
            let (view, doc) = (view_mut!(cx.editor), doc_mut!(cx.editor, &meta.id));
            doc.set_selection(view.id, meta.selection.clone());
            if action.align_view(view, doc.id()) {
                view.ensure_cursor_in_view_center(doc, config.scrolloff);
            }
        },
    )
    .with_preview(|editor, meta| {
        let doc = &editor.documents.get(&meta.id)?;
        let line = meta.selection.primary().cursor_line(doc.text().slice(..));
        Some((meta.id.into(), Some((line, line))))
    })
    .with_title("Jumplist");
    crate::ui::quickfix::show_from_command(cx, picker);
}

fn changed_file_picker(cx: &mut Context) {
    git::changed_file_picker(cx)
}

/// Replaces every changed hunk touched by a selection with its version in the
/// diff base (`HEAD`). Does not save the file; undo with `u`.
pub(crate) fn restore_change_impl(editor: &mut Editor) -> Result<usize, &'static str> {
    let (view, doc) = current!(editor);
    let handle = doc
        .diff_handle()
        .ok_or("No changes to restore: not a tracked file")?;
    let (changes, count) = {
        let diff = handle.load();
        if diff.is_inverted() {
            return Err("Cannot restore changes in this buffer");
        }
        let text = doc.text();
        let base = diff.diff_base();
        let line_ranges = doc.selection(view.id).line_ranges(text.slice(..));
        let mut hunks: Vec<Hunk> = diff
            .hunks_intersecting_line_ranges(line_ranges)
            .cloned()
            .collect();
        hunks.sort_by_key(|hunk| hunk.after.start);
        hunks.dedup_by_key(|hunk| hunk.after.start);

        let end_of = |rope: &Rope, line: u32| {
            if line as usize >= rope.len_lines() {
                rope.len_chars()
            } else {
                rope.line_to_char(line as usize)
            }
        };
        let changes: Vec<(usize, usize, Option<Tendril>)> = hunks
            .iter()
            .map(|hunk| {
                let from = end_of(text, hunk.after.start);
                let to = end_of(text, hunk.after.end);
                let before_from = end_of(base, hunk.before.start);
                let before_to = end_of(base, hunk.before.end);
                let replacement: String = base.slice(before_from..before_to).into();
                (
                    from,
                    to,
                    (!replacement.is_empty()).then(|| replacement.into()),
                )
            })
            .collect();
        let count = changes.len();
        (changes, count)
    };
    if changes.is_empty() {
        return Ok(0);
    }
    let transaction = Transaction::change(doc.text(), changes.into_iter());
    doc.apply(&transaction, view.id);
    Ok(count)
}

fn restore_change(cx: &mut Context) {
    match restore_change_impl(cx.editor) {
        Ok(0) => cx.editor.set_status("No changes under the selections"),
        Ok(count) => cx.editor.set_status(format!(
            "Restored {count} change{} from HEAD",
            if count == 1 { "" } else { "s" }
        )),
        Err(err) => cx.editor.set_error(err),
    }
}

fn git_file_history(cx: &mut Context) {
    git_history::git_file_history(cx.editor, cx.jobs)
}

fn git_history(cx: &mut Context) {
    git_history::git_history(cx.editor, cx.jobs)
}

fn add_to_location_list(cx: &mut Context) {
    quicklist::add_to_location_list(cx)
}

fn location_list_next(cx: &mut Context) {
    quicklist::location_list_next(cx)
}

fn location_list_prev(cx: &mut Context) {
    quicklist::location_list_prev(cx)
}

fn location_list_picker(cx: &mut Context) {
    quicklist::location_list_picker(cx)
}

fn add_to_quicklist(cx: &mut Context) {
    quicklist::add_to_quicklist(cx)
}

fn quicklist_next(cx: &mut Context) {
    quicklist::quicklist_next(cx)
}

fn quicklist_prev(cx: &mut Context) {
    quicklist::quicklist_prev(cx)
}

fn quicklist_next_in_file(cx: &mut Context) {
    quicklist::quicklist_next_in_file(cx)
}

fn quicklist_prev_in_file(cx: &mut Context) {
    quicklist::quicklist_prev_in_file(cx)
}

fn quickfix(cx: &mut Context) {
    cx.callback
        .push(Box::new(|compositor: &mut Compositor, cx| {
            if cx.editor.quickfix_panel.visible {
                ui::quickfix::close(compositor, cx.editor);
            } else {
                ui::quickfix::reopen(compositor, cx.editor);
            }
        }));
}

fn quickfix_focus(cx: &mut Context) {
    cx.callback
        .push(Box::new(|compositor: &mut Compositor, cx| {
            ui::quickfix::reopen(compositor, cx.editor);
        }));
}

fn quicklist_picker(cx: &mut Context) {
    quicklist::quicklist_picker(cx)
}

/// Opens the undo tree of the focused buffer (`Space u`, `:undo-tree`).
pub fn undo_tree(cx: &mut Context) {
    let (view, doc) = current_ref!(cx.editor);
    let (view_id, doc_id) = (view.id, doc.id());
    if let Some(picker) = ui::undo_tree::picker(cx.editor, doc_id, view_id) {
        crate::ui::quickfix::show_from_command(cx, picker);
    }
}

fn snippet_picker(cx: &mut Context) {
    snippets::snippet_picker(cx)
}

fn git_stash_picker(cx: &mut Context) {
    git::git_stash_picker(cx)
}

pub fn command_palette(cx: &mut Context) {
    let register = cx.register;
    let count = cx.count;

    cx.callback.push(Box::new(
        move |compositor: &mut Compositor, cx: &mut compositor::Context| {
            let keymap = compositor.find::<ui::EditorView>().unwrap().keymaps.map()
                [&cx.editor.mode]
                .reverse_map();

            let mut commands: Vec<MappableCommand> = MappableCommand::STATIC_COMMAND_LIST.to_vec();
            // The list, not the map: the map has an entry per alias (and no order).
            commands.extend(typed::TYPABLE_COMMAND_LIST.iter().map(|cmd| {
                MappableCommand::Typable {
                    name: cmd.name.to_owned(),
                    args: String::new(),
                    doc: cmd.doc.to_owned(),
                }
            }));

            // Custom `[commands]` (unless hidden). One that shadows a built-in typable
            // command replaces its entry, as running it does.
            for (name, custom) in &cx.editor.config().commands {
                if custom.hidden {
                    continue;
                }
                let doc = custom
                    .desc
                    .clone()
                    .unwrap_or_else(|| format!("Runs {}", custom.commands.join(", ")));
                let command = MappableCommand::Typable {
                    name: name.clone(),
                    args: String::new(),
                    doc,
                };
                match commands.iter_mut().find(|command| {
                    matches!(command, MappableCommand::Typable { name: other, .. } if other == name)
                }) {
                    Some(existing) => *existing = command,
                    None => commands.push(command),
                }
            }

            if let Some(pm) = &cx.plugin_manager {
                commands.extend(pm.get_commands().into_iter().map(|meta| {
                    MappableCommand::Typable {
                        name: meta.name,
                        args: String::new(),
                        doc: meta.doc,
                    }
                }));
            }

            let columns = [
                ui::PickerColumn::new("name", |item, _| match item {
                    // with its aliases: searching `quickfix` finds `:copen, :quickfix-open`
                    MappableCommand::Typable { name, .. } => {
                        let aliases = typed::TYPABLE_COMMAND_MAP
                            .get(name.as_str())
                            .filter(|cmd| cmd.name == name)
                            .map_or(&[][..], |cmd| cmd.aliases);
                        let mut text = format!(":{name}");
                        for alias in aliases {
                            text.push_str(", :");
                            text.push_str(alias);
                        }
                        text.into()
                    }
                    MappableCommand::Static { name, .. } => (*name).into(),
                    MappableCommand::Macro { .. } => {
                        unreachable!("macros aren't included in the command palette")
                    }
                })
                // The descriptions keep most of the width.
                .max_width(32),
                ui::PickerColumn::new(
                    "bindings",
                    |item: &MappableCommand, keymap: &crate::keymap::ReverseKeymap| {
                        keymap
                            .get(item.name())
                            .map(|bindings| {
                                bindings.iter().fold(String::new(), |mut acc, bind| {
                                    if !acc.is_empty() {
                                        acc.push(' ');
                                    }
                                    for key in bind {
                                        acc.push_str(&key.key_sequence_format());
                                    }
                                    acc
                                })
                            })
                            .unwrap_or_default()
                            .into()
                    },
                )
                .max_width(16),
                ui::PickerColumn::new("doc", |item: &MappableCommand, _| item.doc().into()),
            ];

            let picker = Picker::new(columns, 0, commands, keymap, move |cx, command, _action| {
                let mut ctx = Context {
                    register,
                    count,
                    editor: cx.editor,
                    callback: Vec::new(),
                    on_next_key_callback: None,
                    jobs: cx.jobs,
                    plugin_manager: cx.plugin_manager.clone(),
                };
                let focus = view!(ctx.editor).id;

                command.execute(&mut ctx);

                // What the command asked of the compositor (a picker or a prompt to open,
                // ...), done once the palette is closed.
                for callback in std::mem::take(&mut ctx.callback) {
                    compositor::defer(callback);
                }
                if ctx.on_next_key_callback.is_some() {
                    ctx.editor.set_error(format!(
                        "'{}' waits for another key and can't run from the command palette",
                        command.name()
                    ));
                }

                if ctx.editor.tree.contains(focus) {
                    let config = ctx.editor.config();
                    let mode = ctx.editor.mode();
                    let view = view_mut!(ctx.editor, focus);
                    let doc = doc_mut!(ctx.editor, &view.doc);

                    view.ensure_cursor_in_view(doc, config.scrolloff);

                    if mode != Mode::Insert {
                        doc.append_changes_to_history(view);
                    }
                }
            })
            .with_title("Command Palette")
            // Descriptions are read from their start; the selected one is shown in full.
            .truncate_start(false)
            .wrap_selected(true);
            compositor.push(Box::new(overlaid(
                picker,
                cx.editor.config().fullscreen_overlay,
            )));
        },
    ));
}

fn last_picker(cx: &mut Context) {
    // TODO: last picker does not seem to work well with buffer_picker
    cx.callback.push(Box::new(|compositor, cx| {
        if let Some(picker) = compositor.last_picker.take() {
            compositor.push(picker);
        } else {
            cx.editor.set_error("no last picker")
        }
    }));
}

/// Fallback position to use for [`insert_with_indent`].
enum IndentFallbackPos {
    LineStart,
    LineEnd,
}

// `I` inserts at the first nonwhitespace character of each line with a selection.
// If the line is empty, automatically indent.
fn insert_at_line_start(cx: &mut Context) {
    insert_with_indent(cx, IndentFallbackPos::LineStart);
}

pub(crate) fn blame_line_impl(
    editor: &mut Editor,
    doc_id: DocumentId,
    cursor_line: u32,
    popup: bool,
) {
    let inline_blame_config = &editor.config().inline_blame;
    let Some(doc) = editor.document(doc_id) else {
        return;
    };
    let line_blame = match doc.line_blame_data(cursor_line) {
        result
            if (result.is_ok() && doc.is_blame_potentially_out_of_date)
                || matches!(result, Err(LineBlameError::NotReadyYet) if !inline_blame_config.auto_fetch) =>
        {
            if let Some(path) = doc.path() {
                let tx = editor.handlers.blame.clone();
                helix_event::send_blocking(
                    &tx,
                    helix_view::handlers::BlameEvent {
                        path: path.to_path_buf(),
                        doc_id: doc.id(),
                        line: Some(cursor_line),
                        popup,
                    },
                );
                editor.set_status(format!("Requested blame for {}...", path.display()));
                let doc = editor
                    .document_mut(doc_id)
                    .expect("exists since we return from the function earlier if it does not");
                doc.is_blame_potentially_out_of_date = false;
            } else {
                editor.set_error("Could not get path of document");
            };
            return;
        }
        Ok(line_blame) => line_blame,
        Err(err @ (LineBlameError::NotCommittedYet | LineBlameError::NotReadyYet)) => {
            editor.set_status(err.to_string());
            return;
        }
        Err(err @ LineBlameError::NoFileBlame(_, _)) => {
            editor.set_error(err.to_string());
            return;
        }
    };

    if popup {
        let details = line_blame.details();
        job::dispatch_blocking(move |_editor, compositor| {
            git::show_blame_popup(compositor, details);
        });
    } else {
        let mut line_blame = line_blame;
        let text = line_blame.parse_format(&editor.config().inline_blame.format);
        editor.set_status(text);
    }
}

fn blame_line(cx: &mut Context) {
    let (view, doc) = current_ref!(cx.editor);
    blame_line_impl(cx.editor, doc.id(), doc.cursor_line(view.id) as u32, false);
}

/// Commit details of the current line in a popup; `y` copies the commit id,
/// `Y` the commit message.
fn blame_details(cx: &mut Context) {
    let (view, doc) = current_ref!(cx.editor);
    blame_line_impl(cx.editor, doc.id(), doc.cursor_line(view.id) as u32, true);
}

// `A` inserts at the end of each line with a selection.
// If the line is empty, automatically indent.
fn insert_at_line_end(cx: &mut Context) {
    insert_with_indent(cx, IndentFallbackPos::LineEnd);
}

// Enter insert mode and auto-indent the current line if it is empty.
// If the line is not empty, move the cursor to the specified fallback position.
fn insert_with_indent(cx: &mut Context, cursor_fallback: IndentFallbackPos) {
    let was_select_mode = cx.editor.mode == Mode::Select;
    enter_insert_mode(cx);

    let (view, doc) = current!(cx.editor);
    let loader = cx.editor.syn_loader.load();

    let text = doc.text().slice(..);
    let contents = doc.text();
    let selection = doc.selection(view.id);

    let syntax = doc.syntax();
    let tab_width = doc.tab_width();

    let mut ranges = SmallVec::with_capacity(selection.len());
    let mut offs = 0;

    let mut transaction = Transaction::change_by_selection(contents, selection, |range| {
        let cursor_line = range.cursor_line(text);
        let cursor_line_start = text.line_to_char(cursor_line);

        if line_end_char_index(&text, cursor_line) == cursor_line_start {
            // line is empty => auto indent
            let line_end_index = cursor_line_start;

            let indent = indent::indent_for_newline(
                &loader,
                syntax,
                &doc.config.load().indent_heuristic,
                &doc.indent_style,
                tab_width,
                text,
                cursor_line,
                line_end_index,
                cursor_line,
            );

            // calculate new selection ranges
            let pos = offs + cursor_line_start;
            let indent_width = indent.chars().count();
            ranges.push(Range::point(pos + indent_width));
            offs += indent_width;

            (line_end_index, line_end_index, Some(indent.into()))
        } else {
            // move cursor to the fallback position
            let pos = match cursor_fallback {
                IndentFallbackPos::LineStart => text
                    .line(cursor_line)
                    .first_non_whitespace_char()
                    .map(|ws_offset| ws_offset + cursor_line_start)
                    .unwrap_or(cursor_line_start),
                IndentFallbackPos::LineEnd => line_end_char_index(&text, cursor_line),
            };

            // `put_cursor` reads the old text, so shift by the indents inserted above only after.
            let range = range.put_cursor(text, pos, was_select_mode);
            ranges.push(Range::new(range.anchor + offs, range.head + offs));

            (cursor_line_start, cursor_line_start, None)
        }
    });

    transaction = transaction.with_selection(Selection::new(ranges, selection.primary_index()));
    doc.apply(&transaction, view.id);
}

// Creates an LspCallback that waits for formatting changes to be computed. When they're done,
// it applies them, but only if the doc hasn't changed.
//
// TODO: provide some way to cancel this, probably as part of a more general job cancellation
// scheme
async fn make_format_callback(
    doc_id: DocumentId,
    doc_version: i32,
    view_id: ViewId,
    format: impl Future<Output = Result<Transaction, FormatterError>> + Send + 'static,
    write: Option<(Option<PathBuf>, bool)>,
) -> anyhow::Result<job::Callback> {
    let format = format.await;

    let call: job::Callback = Callback::Editor(Box::new(move |editor| {
        if !editor.documents.contains_key(&doc_id) {
            return;
        }

        // The view can be closed while the formatter runs. The formatting is
        // then dropped, but a save that was asked for must still happen.
        if editor.tree.contains(view_id) {
            let scrolloff = editor.config().scrolloff;
            let doc = doc_mut!(editor, &doc_id);
            let view = view_mut!(editor, view_id);

            match format {
                Ok(format) => {
                    if doc.version() == doc_version {
                        doc.apply(&format, view.id);
                        doc.append_changes_to_history(view);
                        doc.detect_indent_and_line_ending();
                        view.ensure_cursor_in_view(doc, scrolloff);
                    } else {
                        log::info!("discarded formatting changes because the document changed");
                    }
                }
                Err(err) => {
                    if write.is_none() {
                        editor.set_error(err.to_string());
                        return;
                    }
                    log::info!("failed to format '{}': {err}", doc.display_name());
                }
            }
        } else if write.is_none() {
            return;
        }

        if let Some((path, force)) = write {
            if let Err(err) = editor.save(doc_id, path, force) {
                editor.set_error(format!("Error saving: {}", err));
            }
        }
    }));

    Ok(call)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Open {
    Below,
    Above,
}

impl Open {
    pub fn from_signature_help_position(pos: &helix_view::editor::SignatureHelpPosition) -> Self {
        match pos {
            helix_view::editor::SignatureHelpPosition::Above => Self::Above,
            helix_view::editor::SignatureHelpPosition::Below => Self::Below,
        }
    }
}

#[derive(PartialEq)]
pub enum CommentContinuation {
    Enabled,
    Disabled,
}

fn continued_line_comment_token<'a>(
    doc: &'a Document,
    loader: &'a helix_core::syntax::Loader,
    text: RopeSlice,
    line_num: usize,
    byte_pos: usize,
) -> Option<&'a str> {
    if line_num == 0 && text.starts_with("#!") {
        return None;
    }
    if let Some(syntax) = doc.syntax() {
        let mut token = None;
        for layer in syntax.layers_for_byte_range(byte_pos as u32, byte_pos as u32) {
            let config = loader.language(syntax.layer(layer).language).config();
            if let Some(tokens) = config.comment_tokens.as_ref() {
                token = comment::get_comment_token(text, tokens, line_num).or(token);
            }
        }
        // A comment token outside a comment, like `#` in a string, doesn't start a comment.
        // Languages that don't highlight comments always continue the comment.
        token.filter(|_| syntax.is_comment_at(text, loader, byte_pos as u32) != Some(false))
    } else {
        doc.language_config()
            .and_then(|config| config.comment_tokens.as_ref())
            .and_then(|tokens| comment::get_comment_token(text, tokens, line_num))
    }
}

fn open(cx: &mut Context, open: Open, comment_continuation: CommentContinuation) {
    let count = cx.count();
    enter_insert_mode(cx);
    let config = cx.editor.config();
    let (view, doc) = current!(cx.editor);
    let loader = cx.editor.syn_loader.load();
    let mut annotations = view.text_annotations(doc, None);

    let text = doc.text().slice(..);
    let contents = doc.text();
    let selection = doc.selection(view.id);
    let mut offs = 0;

    let mut ranges = SmallVec::with_capacity(selection.len());

    let mut transaction = Transaction::change_by_selection(contents, selection, |range| {
        // if open is Below and next line is folded,
        // move the range to the next visible line, and open Above
        let (range, open) = (open == Open::Below)
            .then(|| {
                let next_line_is_folded = {
                    let next_line = text.char_to_line(prev_grapheme_boundary(text, range.to())) + 1;
                    annotations
                        .folds
                        .superest_fold_containing(next_line, |fold| fold.start.line..=fold.end.line)
                        .is_some()
                };

                next_line_is_folded.then(|| {
                    move_vertically(
                        text,
                        *range,
                        Direction::Forward,
                        1,
                        Movement::Move,
                        &TextFormat::default(),
                        &mut annotations,
                    )
                })
            })
            .flatten()
            .map_or((*range, open), |range| (range, Open::Above));

        // the line number, where the cursor is currently
        let curr_line_num = text.char_to_line(match open {
            Open::Below => graphemes::prev_grapheme_boundary(text, range.to()),
            Open::Above => range.from(),
        });

        // the next line number, where the cursor will be, after finishing the transaction
        let next_new_line_num = match open {
            Open::Below => curr_line_num + 1,
            Open::Above => curr_line_num,
        };

        let above_next_new_line_num = next_new_line_num.saturating_sub(1);

        // Continue the comment leader using the comment tokens of the layer at the current line.
        let continue_comment_token =
            if comment_continuation == CommentContinuation::Enabled && config.continue_comments {
                text.line(curr_line_num)
                    .first_non_whitespace_char()
                    .map(|c| text.char_to_byte(text.line_to_char(curr_line_num) + c))
                    .and_then(|byte| {
                        continued_line_comment_token(doc, &loader, text, curr_line_num, byte)
                    })
            } else {
                None
            };

        // Index to insert newlines after, as well as the char width
        // to use to compensate for those inserted newlines.
        let (above_next_line_end_index, above_next_line_end_width) = if next_new_line_num == 0 {
            (0, 0)
        } else {
            (
                line_end_char_index(&text, above_next_new_line_num),
                doc.line_ending.len_chars(),
            )
        };

        let line = text.line(curr_line_num);
        let indent = match line.first_non_whitespace_char() {
            Some(pos) if continue_comment_token.is_some() => line.slice(..pos).to_string(),
            _ => indent::indent_for_newline(
                &loader,
                doc.syntax(),
                &config.indent_heuristic,
                &doc.indent_style,
                doc.tab_width(),
                text,
                above_next_new_line_num,
                above_next_line_end_index,
                curr_line_num,
            ),
        };

        let indent_len = indent.chars().count();
        let mut text = String::with_capacity(1 + indent.len());

        if open == Open::Above && next_new_line_num == 0 {
            text.push_str(&indent);
            if let Some(token) = continue_comment_token {
                text.push_str(token);
                text.push(' ');
            }
            text.push_str(doc.line_ending.as_str());
        } else {
            text.push_str(doc.line_ending.as_str());
            text.push_str(&indent);

            if let Some(token) = continue_comment_token {
                text.push_str(token);
                text.push(' ');
            }
        }

        let text = text.repeat(count);

        // calculate new selection ranges
        let pos = offs + above_next_line_end_index + above_next_line_end_width;
        let comment_len = continue_comment_token
            .map(|token| token.chars().count() + 1) // `+ 1` for the extra space added
            .unwrap_or_default();
        for i in 0..count {
            // pos                     -> beginning of reference line,
            // + (i * (line_ending_len + indent_len + comment_len)) -> beginning of i'th line from pos (possibly including comment token)
            // + indent_len + comment_len ->        -> indent for i'th line
            ranges.push(Range::point(
                pos + (i * (doc.line_ending.len_chars() + indent_len + comment_len))
                    + indent_len
                    + comment_len,
            ));
        }

        // update the offset for the next range
        offs += text.chars().count();

        (
            above_next_line_end_index,
            above_next_line_end_index,
            Some(text.into()),
        )
    });
    drop(annotations);

    transaction = transaction.with_selection(Selection::new(ranges, selection.primary_index()));

    doc.apply(&transaction, view.id);
}

// o inserts a new line after each line with a selection
fn open_below(cx: &mut Context) {
    open(cx, Open::Below, CommentContinuation::Enabled)
}

// O inserts a new line before each line with a selection
fn open_above(cx: &mut Context) {
    open(cx, Open::Above, CommentContinuation::Enabled)
}

pub(crate) fn normal_mode(cx: &mut Context) {
    cx.editor.enter_normal_mode();
}

// Store a jump on the jumplist.
fn push_jump(view: &mut View, doc: &mut Document) {
    view.push_jump(doc);
}

fn goto_line(cx: &mut Context) {
    goto_line_impl(cx, Movement::Move);
}

fn goto_line_impl(cx: &mut Context, movement: Movement) {
    if cx.count.is_some() {
        let (view, doc) = current!(cx.editor);
        push_jump(view, doc);

        goto_line_without_jumplist(cx.editor, cx.count, movement);
    }
}

fn goto_line_without_jumplist(
    editor: &mut Editor,
    count: Option<NonZeroUsize>,
    movement: Movement,
) {
    if let Some(count) = count {
        let (view, doc) = current!(editor);
        let text = doc.text().slice(..);
        let max_line = if text.line(text.len_lines() - 1).len_chars() == 0 {
            // If the last line is blank, don't jump to it.
            text.len_lines().saturating_sub(2)
        } else {
            text.len_lines() - 1
        };
        let line_idx = std::cmp::min(count.get() - 1, max_line);
        let pos = text.line_to_char(line_idx);
        let selection = doc
            .selection(view.id)
            .clone()
            .transform(|range| range.put_cursor(text, pos, movement == Movement::Extend));

        doc.set_selection(view.id, selection);
    }
}

fn goto_last_line(cx: &mut Context) {
    goto_last_line_impl(cx, Movement::Move)
}

fn extend_to_last_line(cx: &mut Context) {
    goto_last_line_impl(cx, Movement::Extend)
}

fn goto_last_line_impl(cx: &mut Context, movement: Movement) {
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let annotations = &view.fold_annotations(doc);

    // Folds end at most on the last line, `len_lines() - 1`; when one hides it, go to the
    // header of the outermost such fold.
    let last_line = text.len_lines().saturating_sub(1);
    let last_visible_line = if let Some(fold) =
        annotations.superest_fold_containing(last_line, |fold| fold.start.line..=fold.end.line)
    {
        text.char_to_line(fold.header())
    } else {
        last_line
    };

    let line_idx = if text.line(last_visible_line).len_chars() == 0 {
        text.prev_folded_line(annotations, last_visible_line)
    } else {
        last_visible_line
    };

    let pos = text.line_to_char(line_idx);
    let selection = doc
        .selection(view.id)
        .clone()
        .transform(|range| range.put_cursor(text, pos, movement == Movement::Extend));

    push_jump(view, doc);
    doc.set_selection(view.id, selection);
}

fn goto_column(cx: &mut Context) {
    goto_column_impl(cx, Movement::Move);
}

fn extend_to_column(cx: &mut Context) {
    goto_column_impl(cx, Movement::Extend);
}

fn goto_column_impl(cx: &mut Context, movement: Movement) {
    let count = cx.count();
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let selection = doc.selection(view.id).clone().transform(|range| {
        let line = range.cursor_line(text);
        let line_start = text.line_to_char(line);
        let line_end = line_end_char_index(&text, line);
        let pos = graphemes::nth_next_grapheme_boundary(text, line_start, count - 1).min(line_end);
        range.put_cursor(text, pos, movement == Movement::Extend)
    });
    push_jump(view, doc);
    doc.set_selection(view.id, selection);
}

fn goto_last_accessed_file(cx: &mut Context) {
    let view = view_mut!(cx.editor);
    if let Some(alt) = view.docs_access_history.pop() {
        cx.editor.switch(alt, Action::Replace);
    } else {
        cx.editor.set_error("no last accessed buffer")
    }
}

fn goto_last_modification(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let pos = doc.history.get_mut().last_edit_pos();
    let text = doc.text().slice(..);
    if let Some(pos) = pos {
        let selection = doc
            .selection(view.id)
            .clone()
            .transform(|range| range.put_cursor(text, pos, cx.editor.mode == Mode::Select));
        push_jump(view, doc);
        doc.set_selection(view.id, selection);
    }
}

fn goto_older_change(cx: &mut Context) {
    goto_change_in_list(cx, Direction::Backward)
}

fn goto_newer_change(cx: &mut Context) {
    goto_change_in_list(cx, Direction::Forward)
}

/// `g;` / `g,`: to the place of an older / newer change of the buffer (Vim's changelist).
/// A window walks the list from the newest change; a new change starts it again from there.
fn goto_change_in_list(cx: &mut Context, direction: Direction) {
    let count = cx.count();
    let extend = cx.editor.mode == Mode::Select;
    let (view, doc) = current!(cx.editor);
    let list = &doc.changelist;
    let positions = list.positions();
    let walking = view
        .changelist_walk
        .filter(|&(id, generation, _)| id == doc.id() && generation == list.generation())
        .map(|(_, _, index)| index);
    let index = match (direction, walking) {
        (Direction::Backward, Some(index)) => index.checked_sub(count),
        (Direction::Backward, None) => positions.len().checked_sub(count),
        (Direction::Forward, Some(index)) => {
            Some(index + count).filter(|&index| index < positions.len())
        }
        (Direction::Forward, None) => None,
    };
    let Some(index) = index else {
        let message = match (positions.is_empty(), direction) {
            (true, _) => "no changes in this buffer",
            (false, Direction::Backward) => "at the oldest change",
            (false, Direction::Forward) => "at the newest change",
        };
        cx.editor.set_error(message);
        return;
    };
    let text = doc.text().slice(..);
    let position = positions[index].min(text.len_chars());
    view.changelist_walk = Some((doc.id(), list.generation(), index));
    let selection = doc
        .selection(view.id)
        .clone()
        .transform(|range| range.put_cursor(text, position, extend));
    doc.set_selection(view.id, selection);
}

/// `A-Z`: saves the selections, all of them, under a register name (`^` without one), like
/// Kakoune's `Z`.
fn save_selections(cx: &mut Context) {
    let register = cx.register.unwrap_or('^');
    let (view, doc) = current!(cx.editor);
    // (in the text of a revision: the edits made since are mapped when restoring)
    doc.append_changes_to_history(view);
    let saved = helix_view::editor::SavedSelections {
        document: doc.id(),
        revision: doc.get_current_revision(),
        selection: doc.selection(view.id).clone(),
    };
    let count = saved.selection.len();
    cx.editor.saved_selections.insert(register, saved);
    cx.editor.set_status(format!(
        "Saved {count} selection{} in {register}",
        if count == 1 { "" } else { "s" }
    ));
}

/// `A-z`: restores the selections saved under a register name (`^` without one), in their
/// buffer, like Kakoune's `z`.
fn restore_selections(cx: &mut Context) {
    restore_saved_selections(cx, false)
}

/// `A-m`: adds the saved selections to the selections (in the same buffer; in another,
/// they are restored there), to gather cursors from several places.
fn add_saved_selections(cx: &mut Context) {
    restore_saved_selections(cx, true)
}

fn restore_saved_selections(cx: &mut Context, add: bool) {
    let register = cx.register.unwrap_or('^');
    let Some(saved) = cx.editor.saved_selections.get(&register).cloned() else {
        cx.editor
            .set_error(format!("no selections saved in {register}"));
        return;
    };
    let add = add && view!(cx.editor).doc == saved.document;
    if view!(cx.editor).doc != saved.document {
        cx.editor.switch(saved.document, Action::Replace);
    }
    let (view, doc) = current!(cx.editor);
    let restored = doc.map_selection_from_revision(&saved.selection, saved.revision);
    let selection = if add {
        let current = doc.selection(view.id);
        let ranges: SmallVec<[Range; 1]> = current
            .ranges()
            .iter()
            .chain(restored.ranges())
            .copied()
            .collect();
        Selection::new(ranges, current.primary_index())
    } else {
        restored
    };
    push_jump(view, doc);
    doc.set_selection(view.id, selection);
}

fn goto_last_modified_file(cx: &mut Context) {
    let view = view!(cx.editor);
    let alternate_file = view
        .last_modified_docs
        .into_iter()
        .flatten()
        .find(|&id| id != view.doc);
    if let Some(alt) = alternate_file {
        cx.editor.switch(alt, Action::Replace);
    } else {
        cx.editor.set_error("no last modified buffer")
    }
}

fn select_mode(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);

    // Make sure end-of-document selections are also 1-width.
    // (With the exception of being in an empty document, of course.)
    let selection = doc.selection(view.id).clone().transform(|range| {
        if range.is_empty() && range.head == text.len_chars() {
            Range::new(
                graphemes::prev_grapheme_boundary(text, range.anchor),
                range.head,
            )
        } else {
            range
        }
    });
    doc.set_selection(view.id, selection);

    cx.editor.mode = Mode::Select;
}

fn exit_select_mode(cx: &mut Context) {
    if cx.editor.mode == Mode::Select {
        cx.editor.mode = Mode::Normal;
    }
}

fn goto_first_diag(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let selection = match doc.diagnostics().first() {
        Some(diag) => Selection::single(diag.range.start, diag.range.end),
        None => return,
    };
    push_jump(view, doc);
    doc.set_selection(view.id, selection);
    view.diagnostics_handler
        .immediately_show_diagnostic(doc, view.id);
}

fn goto_last_diag(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let selection = match doc.diagnostics().last() {
        Some(diag) => Selection::single(diag.range.start, diag.range.end),
        None => return,
    };
    push_jump(view, doc);
    doc.set_selection(view.id, selection);
    view.diagnostics_handler
        .immediately_show_diagnostic(doc, view.id);
}

fn goto_next_diag(cx: &mut Context) {
    let motion = move |editor: &mut Editor| {
        let (view, doc) = current!(editor);

        let cursor_pos = doc
            .selection(view.id)
            .primary()
            .cursor(doc.text().slice(..));

        let diag = doc
            .diagnostics()
            .iter()
            .find(|diag| diag.range.start > cursor_pos);

        let selection = match diag {
            Some(diag) => Selection::single(diag.range.start, diag.range.end),
            None => return,
        };
        push_jump(view, doc);
        doc.set_selection(view.id, selection);
        view.diagnostics_handler
            .immediately_show_diagnostic(doc, view.id);
    };

    cx.editor.apply_motion(motion);
}

fn goto_prev_diag(cx: &mut Context) {
    let motion = move |editor: &mut Editor| {
        let (view, doc) = current!(editor);

        let cursor_pos = doc
            .selection(view.id)
            .primary()
            .cursor(doc.text().slice(..));

        let diag = doc
            .diagnostics()
            .iter()
            .rev()
            .find(|diag| diag.range.start < cursor_pos);

        let selection = match diag {
            // NOTE: the selection is reversed because we're jumping to the
            // previous diagnostic.
            Some(diag) => Selection::single(diag.range.end, diag.range.start),
            None => return,
        };
        push_jump(view, doc);
        doc.set_selection(view.id, selection);
        view.diagnostics_handler
            .immediately_show_diagnostic(doc, view.id);
    };
    cx.editor.apply_motion(motion)
}

fn goto_first_change(cx: &mut Context) {
    goto_first_change_impl(cx, false);
}

fn goto_last_change(cx: &mut Context) {
    goto_first_change_impl(cx, true);
}

fn goto_first_change_impl(cx: &mut Context, reverse: bool) {
    let editor = &mut cx.editor;
    let (view, doc) = current!(editor);
    if let Some(handle) = doc.diff_handle() {
        let hunk = {
            let diff = handle.load();
            let idx = if reverse {
                diff.len().saturating_sub(1)
            } else {
                0
            };
            diff.nth_hunk(idx)
        };
        if hunk != Hunk::NONE {
            let range = hunk_range(hunk, doc.text().slice(..));
            push_jump(view, doc);
            doc.set_selection(view.id, Selection::single(range.anchor, range.head));
        }
    }
}

fn goto_next_change(cx: &mut Context) {
    goto_next_change_impl(cx, Direction::Forward)
}

fn goto_prev_change(cx: &mut Context) {
    goto_next_change_impl(cx, Direction::Backward)
}

fn goto_next_change_impl(cx: &mut Context, direction: Direction) {
    let count = cx.count() as u32 - 1;
    let motion = move |editor: &mut Editor| {
        let (view, doc) = current!(editor);
        let doc_text = doc.text().slice(..);
        let diff_handle = if let Some(diff_handle) = doc.diff_handle() {
            diff_handle
        } else {
            editor.set_status("Diff is not available in current buffer");
            return;
        };

        let selection = doc.selection(view.id).clone().transform(|range| {
            let cursor_line = range.cursor_line(doc_text) as u32;

            let diff = diff_handle.load();
            let hunk_idx = match direction {
                Direction::Forward => diff
                    .next_hunk(cursor_line)
                    .map(|idx| (idx + count).min(diff.len() - 1)),
                Direction::Backward => diff
                    .prev_hunk(cursor_line)
                    .map(|idx| idx.saturating_sub(count)),
            };
            let Some(hunk_idx) = hunk_idx else {
                return range;
            };
            let hunk = diff.nth_hunk(hunk_idx);
            let new_range = hunk_range(hunk, doc_text);
            if editor.mode == Mode::Select {
                let head = if new_range.head < range.anchor {
                    new_range.anchor
                } else {
                    new_range.head
                };

                Range::new(range.anchor, head)
            } else {
                new_range.with_direction(direction)
            }
        });

        push_jump(view, doc);
        doc.set_selection(view.id, selection)
    };
    cx.editor.apply_motion(motion);
}

/// Returns the [Range] for a [Hunk] in the given text.
/// Additions and modifications cover the added and modified ranges.
/// Deletions are represented as the point at the start of the deletion hunk.
fn hunk_range(hunk: Hunk, text: RopeSlice) -> Range {
    // The diff is computed asynchronously, so `hunk` may predate the latest edit.
    let line_to_char = |line: u32| text.line_to_char((line as usize).min(text.len_lines()));
    let anchor = line_to_char(hunk.after.start);
    let head = if hunk.after.is_empty() {
        (anchor + 1).min(text.len_chars())
    } else {
        line_to_char(hunk.after.end)
    };

    Range::new(anchor, head)
}

pub mod insert {
    use crate::{events::PostInsertChar, key};

    use super::*;
    pub type Hook = fn(&Rope, &Selection, char) -> Option<Transaction>;

    /// Exclude the cursor in range.
    fn exclude_cursor(text: RopeSlice, range: Range, cursor: Range) -> Range {
        if range.to() == cursor.to() && text.len_chars() != cursor.to() {
            Range::new(
                range.from(),
                graphemes::prev_grapheme_boundary(text, cursor.to()),
            )
        } else {
            range
        }
    }

    use helix_core::auto_pairs;
    use helix_view::editor::SmartTabConfig;

    pub fn insert_char(cx: &mut Context, c: char) {
        let (view, doc) = current_ref!(cx.editor);
        let text = doc.text();
        let selection = doc.selection(view.id);

        let loader: &helix_core::syntax::Loader = &cx.editor.syn_loader.load();
        let auto_pairs = doc.auto_pairs(cx.editor, loader, view);

        let insert_char = |range: Range, ch: char| {
            let cursor = range.cursor(text.slice(..));
            let t = Tendril::from_iter([ch]);
            ((cursor, cursor, Some(t)), None)
        };

        let transaction = Transaction::change_by_and_with_selection(text, selection, |range| {
            auto_pairs
                .as_ref()
                .and_then(|ap| {
                    auto_pairs::hook_insert(text, range, c, ap)
                        .map(|(change, range)| (change, Some(range)))
                        .or_else(|| Some(insert_char(*range, c)))
                })
                .unwrap_or_else(|| insert_char(*range, c))
        });

        let doc = doc_mut!(cx.editor, &doc.id());
        doc.apply(&transaction, view.id);

        helix_event::dispatch(PostInsertChar { c, cx });
    }

    pub fn smart_tab(cx: &mut Context) {
        let (view, doc) = current_ref!(cx.editor);
        let view_id = view.id;

        if matches!(
            cx.editor.config().smart_tab,
            Some(SmartTabConfig { enable: true, .. })
        ) {
            let cursors_after_whitespace = doc.selection(view_id).ranges().iter().all(|range| {
                let cursor = range.cursor(doc.text().slice(..));
                let current_line_num = doc.text().char_to_line(cursor);
                let current_line_start = doc.text().line_to_char(current_line_num);
                let left = doc.text().slice(current_line_start..cursor);
                left.chars().all(|c| c.is_whitespace())
            });

            if !cursors_after_whitespace {
                if doc.active_snippet.is_some() {
                    goto_next_tabstop(cx);
                    return;
                }
                // Without a syntax tree there is no parent node to move to.
                if doc.syntax().is_some() {
                    move_parent_node_end(cx);
                    return;
                }
            }
        }

        insert_tab(cx);
    }

    pub fn insert_tab(cx: &mut Context) {
        insert_tab_impl(cx, 1)
    }

    fn insert_tab_impl(cx: &mut Context, count: usize) {
        let (view, doc) = current!(cx.editor);
        // TODO: round out to nearest indentation level (for example a line with 3 spaces should
        // indent by one to reach 4 spaces).

        let indent = Tendril::from(doc.indent_style.as_str().repeat(count));
        let transaction = Transaction::insert(
            doc.text(),
            &doc.selection(view.id).clone().cursors(doc.text().slice(..)),
            indent,
        );
        doc.apply(&transaction, view.id);
    }

    pub fn append_char_interactive(cx: &mut Context) {
        // Save the current mode, so we can restore it later.
        let mode = cx.editor.mode;
        append_mode(cx);
        insert_selection_interactive(cx, mode);
    }

    pub fn insert_char_interactive(cx: &mut Context) {
        let mode = cx.editor.mode;
        insert_mode(cx);
        insert_selection_interactive(cx, mode);
    }

    fn insert_selection_interactive(cx: &mut Context, old_mode: Mode) {
        let count = cx.count();

        // need to wait for next key
        cx.on_next_key(move |cx, event| {
            match event {
                KeyEvent {
                    code: KeyCode::Char(ch),
                    ..
                } => {
                    for _ in 0..count {
                        insert::insert_char(cx, ch)
                    }
                }
                key!(Enter) => {
                    if count != 1 {
                        cx.editor
                            .set_error("inserting multiple newlines not yet supported");
                        return;
                    }
                    insert_newline(cx)
                }
                key!(Tab) => insert_tab_impl(cx, count),
                _ => (),
            };
            // Restore the old mode.
            cx.editor.mode = old_mode;
        });
    }

    pub fn insert_newline(cx: &mut Context) {
        let config = cx.editor.config();
        let (view, doc) = current_ref!(cx.editor);
        let loader = cx.editor.syn_loader.load();
        let text = doc.text().slice(..);
        let line_ending = doc.line_ending.as_str();

        let contents = doc.text();
        let selection = doc.selection(view.id);
        let mut ranges = SmallVec::with_capacity(selection.len());

        // TODO: this is annoying, but we need to do it to properly calculate pos after edits
        let mut global_offs = 0;
        let mut new_text = String::new();

        let mut last_pos = 0;
        let mut transaction = Transaction::change_by_selection(contents, selection, |range| {
            // Tracks the number of trailing whitespace characters deleted by this selection.
            let mut chars_deleted = 0;
            let pos = range.cursor(text);

            let prev = if pos == 0 {
                ' '
            } else {
                contents.char(pos - 1)
            };
            let curr = contents.get_char(pos).unwrap_or(' ');

            let current_line = text.char_to_line(pos);
            let line_start = text.line_to_char(current_line);

            // Continue the comment leader using the comment tokens of the layer at the comment
            // leader (i.e. the first non-whitespace char on the line). Looking up at the cursor
            // would land inside an injected layer (e.g. `comment`, or markdown in a doc comment)
            // and miss the host language's tokens.
            let continue_comment_token = if config.continue_comments {
                text.line(current_line)
                    .first_non_whitespace_char()
                    .map(|c| text.char_to_byte(line_start + c))
                    .and_then(|byte| {
                        continued_line_comment_token(doc, &loader, text, current_line, byte)
                    })
            } else {
                None
            };

            let (from, to, local_offs) = if let Some(idx) =
                text.slice(line_start..pos).last_non_whitespace_char()
            {
                let first_trailing_whitespace_char = (line_start + idx + 1).clamp(last_pos, pos);
                last_pos = pos;
                let line = text.line(current_line);

                let indent = match line.first_non_whitespace_char() {
                    Some(pos) if continue_comment_token.is_some() => line.slice(..pos).to_string(),
                    _ => indent::indent_for_newline(
                        &loader,
                        doc.syntax(),
                        &config.indent_heuristic,
                        &doc.indent_style,
                        doc.tab_width(),
                        text,
                        current_line,
                        pos,
                        current_line,
                    ),
                };

                let loader: &helix_core::syntax::Loader = &cx.editor.syn_loader.load();
                // If we are between pairs (such as brackets), we want to
                // insert an additional line which is indented one level
                // more and place the cursor there
                let on_auto_pair = doc
                    .auto_pairs(cx.editor, loader, view)
                    .and_then(|pairs| pairs.get(prev))
                    .is_some_and(|pair| pair.open == prev && pair.close == curr);

                let local_offs = if let Some(token) = continue_comment_token {
                    new_text.reserve_exact(line_ending.len() + indent.len() + token.len() + 1);
                    new_text.push_str(line_ending);
                    new_text.push_str(&indent);
                    new_text.push_str(token);
                    new_text.push(' ');
                    new_text.chars().count()
                } else if on_auto_pair {
                    // line where the cursor will be
                    let inner_indent = indent.clone() + doc.indent_style.as_str();
                    new_text
                        .reserve_exact(line_ending.len() * 2 + indent.len() + inner_indent.len());
                    new_text.push_str(line_ending);
                    new_text.push_str(&inner_indent);

                    // line where the matching pair will be
                    let local_offs = new_text.chars().count();
                    new_text.push_str(line_ending);
                    new_text.push_str(&indent);

                    local_offs
                } else {
                    new_text.reserve_exact(line_ending.len() + indent.len());
                    new_text.push_str(line_ending);
                    new_text.push_str(&indent);

                    new_text.chars().count()
                };

                // Note that `first_trailing_whitespace_char` is at least `pos` so this unsigned
                // subtraction cannot underflow.
                chars_deleted = pos - first_trailing_whitespace_char;

                (
                    first_trailing_whitespace_char,
                    pos,
                    local_offs as isize - chars_deleted as isize,
                )
            } else {
                // If the current line is all whitespace, insert a line ending at the beginning of
                // the current line. This makes the current line empty and the new line contain the
                // indentation of the old line.
                new_text.push_str(line_ending);

                (line_start, line_start, new_text.chars().count() as isize)
            };

            let new_range = if range.cursor(text) > range.anchor {
                // when appending, extend the range by local_offs
                Range::new(
                    (range.anchor as isize + global_offs) as usize,
                    (range.head as isize + local_offs + global_offs) as usize,
                )
            } else {
                // when inserting, slide the range by local_offs
                Range::new(
                    (range.anchor as isize + local_offs + global_offs) as usize,
                    (range.head as isize + local_offs + global_offs) as usize,
                )
            };

            // TODO: range replace or extend
            // range.replace(|range| range.is_empty(), head); -> fn extend if cond true, new head pos
            // can be used with cx.mode to do replace or extend on most changes
            ranges.push(new_range);
            global_offs += new_text.chars().count() as isize - chars_deleted as isize;
            let tendril = Tendril::from(&new_text);
            new_text.clear();

            (from, to, Some(tendril))
        });

        transaction = transaction.with_selection(Selection::new(ranges, selection.primary_index()));

        let (view, doc) = current!(cx.editor);
        doc.apply(&transaction, view.id);
    }

    fn dedent(doc: &Document, range: &Range) -> Option<Deletion> {
        let text = doc.text().slice(..);
        let pos = range.cursor(text);
        let line_start_pos = text.line_to_char(range.cursor_line(text));

        // consider to delete by indent level if all characters before `pos` are indent units.
        let fragment = Cow::from(text.slice(line_start_pos..pos));

        if fragment.is_empty() || !fragment.chars().all(|ch| ch == ' ' || ch == '\t') {
            return None;
        }

        if text.get_char(pos.saturating_sub(1)) == Some('\t') {
            // fast path, delete one char
            return Some((graphemes::nth_prev_grapheme_boundary(text, pos, 1), pos));
        }

        let tab_width = doc.tab_width();
        let indent_width = doc.indent_width();

        let width: usize = fragment
            .chars()
            .map(|ch| {
                if ch == '\t' {
                    tab_width
                } else {
                    // it can be none if it still meet control characters other than '\t'
                    // here just set the width to 1 (or some value better?).
                    ch.width().unwrap_or(1)
                }
            })
            .sum();

        // round down to nearest unit
        let mut drop = width % indent_width;

        // if it's already at a unit, consume a whole unit
        if drop == 0 {
            drop = indent_width
        };

        let mut chars = fragment.chars().rev();
        let mut start = pos;

        for _ in 0..drop {
            // delete up to `drop` spaces
            match chars.next() {
                Some(' ') => start -= 1,
                _ => break,
            }
        }

        Some((start, pos)) // delete!
    }

    pub fn delete_char_backward(cx: &mut Context) {
        let count = cx.count();
        let (view, doc) = current_ref!(cx.editor);
        let text = doc.text().slice(..);

        let loader: &helix_core::syntax::Loader = &cx.editor.syn_loader.load();
        let auto_pairs = doc.auto_pairs(cx.editor, loader, view);

        let transaction = Transaction::delete_by_and_with_selection(
            doc.text(),
            doc.selection(view.id),
            |range| {
                let pos = range.cursor(text);

                log::debug!("cursor: {}, len: {}", pos, text.len_chars());

                if pos == 0 {
                    return ((pos, pos), None);
                }

                dedent(doc, range)
                    .map(|dedent| (dedent, None))
                    .or_else(|| {
                        // [TODO] should this be fixed to get the auto pairs for
                        // each selection after 46af40017c0704142516b5740cf1a000ba4fd7c1 ?
                        auto_pairs::hook_delete(doc.text(), range, auto_pairs?)
                            .map(|(delete, new_range)| (delete, Some(new_range)))
                    })
                    .unwrap_or_else(|| {
                        (
                            (graphemes::nth_prev_grapheme_boundary(text, pos, count), pos),
                            None,
                        )
                    })
            },
        );

        log::debug!("delete_char_backward transaction: {:?}", transaction);

        let doc = doc_mut!(cx.editor, &doc.id());
        doc.apply(&transaction, view.id);
    }

    pub fn delete_char_forward(cx: &mut Context) {
        let count = cx.count();
        delete_by_selection_insert_mode(
            cx,
            |text, range| {
                let pos = range.cursor(text);
                (pos, graphemes::nth_next_grapheme_boundary(text, pos, count))
            },
            Direction::Forward,
        )
    }

    pub fn delete_word_backward(cx: &mut Context) {
        let count = cx.count();
        delete_by_selection_insert_mode(
            cx,
            |text, range| {
                let anchor = movement::move_prev_word_start(
                    text,
                    &TextAnnotations::default(),
                    *range,
                    count,
                )
                .from();
                let next = Range::new(anchor, range.cursor(text));
                let range = exclude_cursor(text, next, *range);
                (range.from(), range.to())
            },
            Direction::Backward,
        );
    }

    pub fn delete_word_forward(cx: &mut Context) {
        let count = cx.count();
        delete_by_selection_insert_mode(
            cx,
            |text, range| {
                let head =
                    movement::move_next_word_end(text, &TextAnnotations::default(), *range, count)
                        .to();
                (range.cursor(text), head)
            },
            Direction::Forward,
        );
    }
}

// Undo / Redo

fn undo(cx: &mut Context) {
    let count = cx.count();
    let (view, doc) = current!(cx.editor);
    for _ in 0..count {
        if !doc.undo(view) {
            cx.editor.set_status("Already at oldest change");
            break;
        }
    }
}

fn redo(cx: &mut Context) {
    let count = cx.count();
    let (view, doc) = current!(cx.editor);
    for _ in 0..count {
        if !doc.redo(view) {
            cx.editor.set_status("Already at newest change");
            break;
        }
    }
}

fn earlier(cx: &mut Context) {
    let count = cx.count();
    let (view, doc) = current!(cx.editor);
    for _ in 0..count {
        // rather than doing in batch we do this so get error halfway
        if !doc.earlier(view, UndoKind::Steps(1)) {
            cx.editor.set_status("Already at oldest change");
            break;
        }
    }
}

fn later(cx: &mut Context) {
    let count = cx.count();
    let (view, doc) = current!(cx.editor);
    for _ in 0..count {
        // rather than doing in batch we do this so get error halfway
        if !doc.later(view, UndoKind::Steps(1)) {
            cx.editor.set_status("Already at newest change");
            break;
        }
    }
}

fn commit_undo_checkpoint(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    doc.append_changes_to_history(view);
}

// Yank / Paste

fn yank(cx: &mut Context) {
    yank_impl(
        cx.editor,
        cx.jobs,
        cx.register
            .unwrap_or(cx.editor.config().default_yank_register),
    );
    exit_select_mode(cx);
}

fn yank_to_clipboard(cx: &mut Context) {
    yank_impl(cx.editor, cx.jobs, '+');
    exit_select_mode(cx);
}

fn yank_to_primary_clipboard(cx: &mut Context) {
    yank_impl(cx.editor, cx.jobs, '*');
    exit_select_mode(cx);
}

/// Saves `values` as the persisted clipboard, which startup restores into the `"` register.
///
/// Only a write to `"` or to the configured default yank register (the register a plain yank or
/// delete fills) is persisted, so yanking into a named register does not overwrite the persisted
/// clipboard, and the black hole register `_` never writes. The file is written on a blocking
/// thread, not the UI thread; the write is waited for before exiting, and a write that finishes
/// after a newer one is dropped so the file always holds the latest yank.
fn persist_clipboard(
    config: &helix_view::editor::Config,
    jobs: &Jobs,
    register: char,
    values: &[String],
) {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    static REQUESTED: AtomicU64 = AtomicU64::new(0);
    static WRITTEN: Mutex<u64> = Mutex::new(0);

    // The default registers and the system clipboards (`Space y`) persist, as they
    // always did; the black hole and named registers never overwrite the file.
    if !config.persistence.clipboard
        || !matches!(register, '"' | '+' | '*') && register != config.default_yank_register
    {
        return;
    }

    let seq = REQUESTED.fetch_add(1, Ordering::Relaxed) + 1;
    let values = values.to_vec();
    jobs.add(
        job::Job::new(async move {
            tokio::task::spawn_blocking(move || {
                let mut written = WRITTEN
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if *written < seq {
                    persistence::write_clipboard_file(&values);
                    *written = seq;
                }
            })
            .await?;
            Ok(())
        })
        .wait_before_exiting(),
    );
}

fn yank_impl(editor: &mut Editor, jobs: &Jobs, register: char) {
    let (view, doc) = current!(editor);
    let text = doc.text().slice(..);

    let values: Vec<String> = doc
        .selection(view.id)
        .fragments(text)
        .map(Cow::into_owned)
        .collect();
    let selections = values.len();
    let flashed = yanked_ranges(doc.selection(view.id).iter());

    persist_clipboard(&editor.config.load(), jobs, register, &values);

    match editor.registers.write(register, values) {
        Ok(_) => {
            editor.flash_yank(flashed);
            editor.set_status(format!(
                "yanked {selections} selection{} to register {register}",
                if selections == 1 { "" } else { "s" }
            ))
        }
        Err(err) => editor.set_error(err.to_string()),
    }
}

/// The char ranges of the selections yanked, for [`Editor::flash_yank`].
fn yanked_ranges<'a>(
    ranges: impl Iterator<Item = &'a helix_core::Range>,
) -> Vec<std::ops::Range<usize>> {
    ranges.map(|range| range.from()..range.to()).collect()
}

fn yank_joined_impl(editor: &mut Editor, separator: &str, register: char) {
    let (view, doc) = current!(editor);
    let text = doc.text().slice(..);

    let selection = doc.selection(view.id);
    let selections = selection.len();
    let flashed = yanked_ranges(selection.iter());
    let joined = selection
        .fragments(text)
        .fold(String::new(), |mut acc, fragment| {
            if !acc.is_empty() {
                acc.push_str(separator);
            }
            acc.push_str(&fragment);
            acc
        });

    match editor.registers.write(register, vec![joined]) {
        Ok(_) => {
            editor.flash_yank(flashed);
            editor.set_status(format!(
                "joined and yanked {selections} selection{} to register {register}",
                if selections == 1 { "" } else { "s" }
            ))
        }
        Err(err) => editor.set_error(err.to_string()),
    }
}

fn yank_joined(cx: &mut Context) {
    let separator = doc!(cx.editor).line_ending.as_str();
    yank_joined_impl(
        cx.editor,
        separator,
        cx.register
            .unwrap_or(cx.editor.config().default_yank_register),
    );
    exit_select_mode(cx);
}

fn yank_joined_to_clipboard(cx: &mut Context) {
    let line_ending = doc!(cx.editor).line_ending;
    yank_joined_impl(cx.editor, line_ending.as_str(), '+');
    exit_select_mode(cx);
}

fn yank_joined_to_primary_clipboard(cx: &mut Context) {
    let line_ending = doc!(cx.editor).line_ending;
    yank_joined_impl(cx.editor, line_ending.as_str(), '*');
    exit_select_mode(cx);
}

fn yank_primary_selection_impl(editor: &mut Editor, register: char) {
    let (view, doc) = current!(editor);
    let text = doc.text().slice(..);

    let primary = doc.selection(view.id).primary();
    let selection = primary.fragment(text).to_string();
    let flashed = yanked_ranges(std::iter::once(&primary));

    match editor.registers.write(register, vec![selection]) {
        Ok(_) => {
            editor.flash_yank(flashed);
            editor.set_status(format!("yanked primary selection to register {register}",))
        }
        Err(err) => editor.set_error(err.to_string()),
    }
}

fn yank_main_selection_to_clipboard(cx: &mut Context) {
    yank_primary_selection_impl(cx.editor, '+');
    exit_select_mode(cx);
}

fn yank_main_selection_to_primary_clipboard(cx: &mut Context) {
    yank_primary_selection_impl(cx.editor, '*');
    exit_select_mode(cx);
}

#[derive(Copy, Clone)]
enum Paste {
    Before,
    After,
    Cursor,
}

static LINE_ENDING_REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\r\n|\r|\n").unwrap());

fn paste_impl(
    values: &[String],
    doc: &mut Document,
    view: &mut View,
    action: Paste,
    count: usize,
    mode: Mode,
) {
    if values.is_empty() {
        return;
    }

    if mode == Mode::Insert {
        doc.append_changes_to_history(view);
    }

    // if any of values ends with a line ending, it's linewise paste
    let linewise = values
        .iter()
        .any(|value| get_line_ending_of_str(value).is_some());

    let map_value = |value| {
        let value = LINE_ENDING_REGEX.replace_all(value, doc.line_ending.as_str());
        let mut out = Tendril::from(value.as_ref());
        for _ in 1..count {
            out.push_str(&value);
        }
        out
    };

    let repeat = std::iter::repeat(
        // `values` is asserted to have at least one entry above.
        map_value(values.last().unwrap()),
    );

    let mut values = values.iter().map(|value| map_value(value)).chain(repeat);

    let text = doc.text();
    let selection = doc.selection(view.id);
    let annotations = view.fold_annotations(doc);

    let mut offset = 0;
    let mut ranges = SmallVec::with_capacity(selection.len());

    let mut transaction = Transaction::change_by_selection(text, selection, |range| {
        let pos = match (action, linewise) {
            // paste linewise before
            (Paste::Before, true) => text.line_to_char(text.char_to_line(range.from())),
            // paste linewise after
            (Paste::After, true) => {
                let line = range.line_range(text.slice(..)).1;
                text.line_to_char(text.slice(..).next_folded_line(&annotations, line))
            }
            // paste insert
            (Paste::Before, false) => range.from(),
            // paste append
            (Paste::After, false) => text.slice(..).next_folded_char(
                &annotations,
                prev_grapheme_boundary(text.slice(..), range.to()),
            ),
            // paste at cursor
            (Paste::Cursor, _) => range.cursor(text.slice(..)),
        };

        let value = values.next();

        let value_len = value
            .as_ref()
            .map(|content| content.chars().count())
            .unwrap_or_default();
        let anchor = offset + pos;

        let new_range = Range::new(anchor, anchor + value_len).with_direction(range.direction());
        ranges.push(new_range);
        offset += value_len;

        (pos, pos, value)
    });

    if mode == Mode::Normal {
        transaction = transaction.with_selection(Selection::new(ranges, selection.primary_index()));
    }

    doc.apply(&transaction, view.id);
    doc.append_changes_to_history(view);
}

pub(crate) fn paste_bracketed_value(cx: &mut Context, contents: String) {
    let count = cx.count();
    let paste = match cx.editor.mode {
        Mode::Insert | Mode::Select => Paste::Cursor,
        Mode::Normal => Paste::Before,
    };
    let (view, doc) = current!(cx.editor);
    paste_impl(&[contents], doc, view, paste, count, cx.editor.mode);
    exit_select_mode(cx);
}

fn paste_clipboard_after(cx: &mut Context) {
    paste(cx.editor, '+', Paste::After, cx.count());
    exit_select_mode(cx);
}

fn paste_clipboard_before(cx: &mut Context) {
    paste(cx.editor, '+', Paste::Before, cx.count());
    exit_select_mode(cx);
}

fn paste_primary_clipboard_after(cx: &mut Context) {
    paste(cx.editor, '*', Paste::After, cx.count());
    exit_select_mode(cx);
}

fn paste_primary_clipboard_before(cx: &mut Context) {
    paste(cx.editor, '*', Paste::Before, cx.count());
    exit_select_mode(cx);
}

/// `Alt-r`: asks for a text and replaces every selection with it. `.` replaces the selections
/// that exist then with the same text.
fn replace_selections_with_text(cx: &mut Context) {
    let prompt = ui::Prompt::new(
        "replace:".into(),
        None,
        ui::completers::none,
        |cx, input: &str, event: PromptEvent| {
            if event != PromptEvent::Validate || input.is_empty() {
                return;
            }
            replace_selections_with(cx.editor, input);

            // `.` repeats "change the selections, type the text": the same thing, seen from
            // the insert mode the editor view replays.
            let keys: Vec<_> = input
                .chars()
                .map(|c| {
                    ui::editor::InsertEvent::Key(KeyEvent {
                        code: KeyCode::Char(c),
                        modifiers: helix_view::keyboard::KeyModifiers::NONE,
                    })
                })
                .collect();
            cx.jobs.callback(async move {
                let callback = crate::job::Callback::EditorCompositor(Box::new(
                    move |_editor: &mut Editor, compositor: &mut Compositor| {
                        if let Some(view) = compositor.find::<ui::EditorView>() {
                            view.last_insert = (MappableCommand::change_selection_noyank, keys);
                        }
                    },
                ));
                Ok(callback)
            });
        },
    );
    cx.push_layer(Box::new(prompt));
}

fn replace_selections_with(editor: &mut Editor, text: &str) {
    let scrolloff = editor.config().scrolloff;
    let (view, doc) = current!(editor);
    let text = Tendril::from(text);
    let selection = doc.selection(view.id);
    let transaction = Transaction::change_by_selection(doc.text(), selection, |range| {
        (range.from(), range.to(), Some(text.clone()))
    });
    doc.apply(&transaction, view.id);
    doc.append_changes_to_history(view);
    view.ensure_cursor_in_view(doc, scrolloff);
}

fn replace_with_yanked(cx: &mut Context) {
    replace_with_yanked_impl(
        cx.editor,
        cx.register
            .unwrap_or(cx.editor.config().default_yank_register),
        cx.count(),
    );
    exit_select_mode(cx);
}

fn replace_with_yanked_impl(editor: &mut Editor, register: char, count: usize) {
    let Some(values) = editor
        .registers
        .read(register, editor)
        .filter(|values| values.len() > 0)
    else {
        return;
    };
    let scrolloff = editor.config().scrolloff;
    let (view, doc) = current_ref!(editor);

    let map_value = |value: &Cow<str>| {
        let value = LINE_ENDING_REGEX.replace_all(value, doc.line_ending.as_str());
        let mut out = Tendril::from(value.as_ref());
        for _ in 1..count {
            out.push_str(&value);
        }
        out
    };
    let mut values_rev = values.rev().peekable();
    // `values` is asserted to have at least one entry above.
    let last = values_rev.peek().unwrap();
    let repeat = std::iter::repeat(map_value(last));
    let mut values = values_rev
        .rev()
        .map(|value| map_value(&value))
        .chain(repeat);
    let selection = doc.selection(view.id);
    let transaction = Transaction::change_by_selection(doc.text(), selection, |range| {
        if !range.is_empty() {
            (range.from(), range.to(), Some(values.next().unwrap()))
        } else {
            (range.from(), range.to(), None)
        }
    });
    drop(values);

    let (view, doc) = current!(editor);
    doc.apply(&transaction, view.id);
    doc.append_changes_to_history(view);
    view.ensure_cursor_in_view(doc, scrolloff);
}

fn replace_selections_with_clipboard(cx: &mut Context) {
    replace_with_yanked_impl(cx.editor, '+', cx.count());
    exit_select_mode(cx);
}

fn replace_selections_with_primary_clipboard(cx: &mut Context) {
    replace_with_yanked_impl(cx.editor, '*', cx.count());
    exit_select_mode(cx);
}

fn paste(editor: &mut Editor, register: char, pos: Paste, count: usize) {
    let Some(values) = editor.registers.read(register, editor) else {
        return;
    };
    let values: Vec<_> = values.map(|value| value.to_string()).collect();

    let (view, doc) = current!(editor);
    paste_impl(&values, doc, view, pos, count, editor.mode);
}

fn paste_after(cx: &mut Context) {
    paste(
        cx.editor,
        cx.register
            .unwrap_or(cx.editor.config().default_yank_register),
        Paste::After,
        cx.count(),
    );
    exit_select_mode(cx);
}

fn paste_before(cx: &mut Context) {
    paste(
        cx.editor,
        cx.register
            .unwrap_or(cx.editor.config().default_yank_register),
        Paste::Before,
        cx.count(),
    );
    exit_select_mode(cx);
}

fn get_lines(doc: &Document, view_id: ViewId) -> Vec<usize> {
    let mut lines = Vec::new();

    // Get all line numbers
    for range in doc.selection(view_id) {
        let (start, end) = range.line_range(doc.text().slice(..));

        for line in start..=end {
            lines.push(line)
        }
    }
    lines.sort_unstable(); // sorting by usize so _unstable is preferred
    lines.dedup();
    lines
}

fn indent(cx: &mut Context) {
    let count = cx.count();
    let (view, doc) = current!(cx.editor);
    let lines = get_lines(doc, view.id);

    // Indent by one level
    let indent = Tendril::from(doc.indent_style.as_str().repeat(count));

    let transaction = Transaction::change(
        doc.text(),
        lines.into_iter().filter_map(|line| {
            let is_blank = doc.text().line(line).chunks().all(|s| s.trim().is_empty());
            if is_blank {
                return None;
            }
            let pos = doc.text().line_to_char(line);
            Some((pos, pos, Some(indent.clone())))
        }),
    );
    doc.apply(&transaction, view.id);
    exit_select_mode(cx);
}

fn unindent(cx: &mut Context) {
    let count = cx.count();
    let (view, doc) = current!(cx.editor);
    let lines = get_lines(doc, view.id);
    let mut changes = Vec::with_capacity(lines.len());
    let tab_width = doc.tab_width();
    let indent_width = count * doc.indent_width();

    for line_idx in lines {
        let line = doc.text().line(line_idx);
        let mut width = 0;
        let mut pos = 0;

        for ch in line.chars() {
            match ch {
                ' ' => width += 1,
                '\t' => width = (width / tab_width + 1) * tab_width,
                _ => break,
            }

            pos += 1;

            if width >= indent_width {
                break;
            }
        }

        // now delete from start to first non-blank
        if pos > 0 {
            let start = doc.text().line_to_char(line_idx);
            changes.push((start, start + pos, None))
        }
    }

    let transaction = Transaction::change(doc.text(), changes.into_iter());

    doc.apply(&transaction, view.id);
    exit_select_mode(cx);
}

fn format_selections(cx: &mut Context) {
    use helix_lsp::{lsp, util::range_to_lsp_range};

    let (view, doc) = current!(cx.editor);
    let view_id = view.id;

    // via lsp if available
    // TODO: else via tree-sitter indentation calculations

    if doc.selection(view_id).len() != 1 {
        cx.editor
            .set_error("format_selections only supports a single selection for now");
        return;
    }

    // TODO extra LanguageServerFeature::FormatSelections?
    // maybe such that LanguageServerFeature::Format contains it as well
    let Some(language_server) = doc
        .language_servers_with_feature(LanguageServerFeature::Format)
        .find(|ls| {
            matches!(
                ls.capabilities().document_range_formatting_provider,
                Some(lsp::OneOf::Left(true) | lsp::OneOf::Right(_))
            )
        })
    else {
        cx.editor
            .set_error("No configured language server supports range formatting");
        return;
    };

    let offset_encoding = language_server.offset_encoding();
    let ranges: Vec<lsp::Range> = doc
        .selection(view_id)
        .iter()
        .map(|range| range_to_lsp_range(doc.text(), *range, offset_encoding))
        .collect();

    // TODO: handle fails
    // TODO: concurrent map over all ranges

    let range = ranges[0];

    let future = language_server
        .text_document_range_formatting(
            doc.identifier(),
            range,
            lsp::FormattingOptions {
                tab_size: doc.tab_width() as u32,
                insert_spaces: matches!(doc.indent_style, IndentStyle::Spaces(_)),
                ..Default::default()
            },
            None,
        )
        .unwrap();

    let text = doc.text().clone();
    let doc_id = doc.id();
    let doc_version = doc.version();

    tokio::spawn(async move {
        match future.await {
            Ok(Some(res)) => {
                let transaction =
                    helix_lsp::util::generate_transaction_from_edits(&text, res, offset_encoding);
                job::dispatch(move |editor, _compositor| {
                    if !editor.tree.contains(view_id) {
                        return;
                    }
                    let view = editor.tree.get_mut(view_id);
                    let Some(doc) = editor.documents.get_mut(&doc_id) else {
                        return;
                    };
                    // Updating a desynced document causes problems with applying the transaction
                    if doc.version() != doc_version {
                        return;
                    }
                    doc.apply(&transaction, view_id);
                    doc.append_changes_to_history(view);
                })
                .await
            }
            Err(err) => log::error!("format sections failed: {err}"),
            Ok(None) => (),
        }
    });
}

fn join_selections_impl(cx: &mut Context, select_space: bool) {
    use movement::skip_while;
    let loader = cx.editor.syn_loader.load();
    let (view, doc) = current!(cx.editor);
    let text = doc.text();
    let slice = text.slice(..);

    let mut changes = Vec::new();

    // Joining onto the empty line after a final newline would delete that newline.
    let last_line = slice.char_to_line(slice.len_chars().saturating_sub(1));

    for selection in doc.selection(view.id) {
        let (start, mut end) = selection.line_range(slice);
        if start == end {
            end += 1;
        }
        let end = end.min(last_line);
        let lines = start..end;

        changes.reserve(lines.len());

        let first_line_idx = slice.line_to_char(start);
        let first_line_idx = skip_while(slice, first_line_idx, |ch| matches!(ch, ' ' | '\t'))
            .unwrap_or(first_line_idx);
        let mut current_comment_token = continued_line_comment_token(
            doc,
            &loader,
            slice,
            start,
            slice.char_to_byte(first_line_idx),
        );

        for line in lines {
            let start = line_end_char_index(&slice, line);
            let mut end = text.line_to_char(line + 1);
            end = skip_while(slice, end, |ch| matches!(ch, ' ' | '\t')).unwrap_or(end);
            if let Some(token) =
                continued_line_comment_token(doc, &loader, slice, line + 1, slice.char_to_byte(end))
            {
                if Some(token) == current_comment_token {
                    end += token.chars().count();
                    end = skip_while(slice, end, |ch| matches!(ch, ' ' | '\t')).unwrap_or(end);
                } else {
                    // update current token, but don't delete this one.
                    current_comment_token = Some(token);
                }
            }

            let separator = if end == line_end_char_index(&slice, line + 1) {
                // the joining line contains only space-characters => don't include a whitespace when joining
                None
            } else {
                Some(Tendril::from(" "))
            };
            changes.push((start, end, separator));
        }
    }

    // nothing to do, bail out early to avoid crashes later
    if changes.is_empty() {
        return;
    }

    changes.sort_unstable_by_key(|(from, _to, _text)| *from);
    changes.dedup();

    // select inserted spaces
    let transaction = if select_space {
        let mut offset: usize = 0;
        let ranges: SmallVec<_> = changes
            .iter()
            .filter_map(|change| {
                if change.2.is_some() {
                    let range = Range::point(change.0 - offset);
                    offset += change.1 - change.0 - 1; // -1 adjusts for the replacement of the range by a space
                    Some(range)
                } else {
                    offset += change.1 - change.0;
                    None
                }
            })
            .collect();
        let t = Transaction::change(text, changes.into_iter());
        if ranges.is_empty() {
            t
        } else {
            let selection = Selection::new(ranges, 0);
            t.with_selection(selection)
        }
    } else {
        Transaction::change(text, changes.into_iter())
    };

    doc.apply(&transaction, view.id);
}

fn keep_or_remove_selections_impl(cx: &mut Context, remove: bool) {
    // keep or remove selections matching regex
    let reg = cx.register.unwrap_or('/');
    ui::regex_prompt(
        cx,
        if remove { "remove:" } else { "keep:" }.into(),
        Some(reg),
        ui::completers::none,
        move |cx, regex, event| {
            let (view, doc) = current!(cx.editor);
            if !matches!(event, PromptEvent::Update | PromptEvent::Validate) {
                return;
            }
            let text = doc.text().slice(..);

            if let Some(selection) =
                selection::keep_or_remove_matches(text, doc.selection(view.id), &regex, remove)
            {
                doc.set_selection(view.id, selection);
            } else if event == PromptEvent::Validate {
                cx.editor.set_error("no selections remaining");
            }
        },
    )
}

fn join_selections(cx: &mut Context) {
    join_selections_impl(cx, false)
}

fn join_selections_space(cx: &mut Context) {
    join_selections_impl(cx, true)
}

fn keep_selections(cx: &mut Context) {
    keep_or_remove_selections_impl(cx, false)
}

fn remove_selections(cx: &mut Context) {
    keep_or_remove_selections_impl(cx, true)
}

fn keep_primary_selection(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    // TODO: handle count

    let range = doc.selection(view.id).primary();
    doc.set_selection(view.id, Selection::single(range.anchor, range.head));
}

fn remove_primary_selection(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    // TODO: handle count

    let selection = doc.selection(view.id);
    if selection.len() == 1 {
        cx.editor.set_error("no selections remaining");
        return;
    }
    let index = selection.primary_index();
    let selection = selection.clone().remove(index);

    doc.set_selection(view.id, selection);
}

pub fn completion(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let range = doc.selection(view.id).primary();
    let text = doc.text().slice(..);
    let cursor = range.cursor(text);

    cx.editor
        .handlers
        .trigger_completions(cursor, doc.id(), view.id);
}

/// Inserts the visible inline completion (ghost text) at the cursor.
pub fn inline_completion_accept(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let Some(completion) = doc.inline_completion(view.id).cloned() else {
        return;
    };
    doc.inline_completions.clear();

    let transaction = Transaction::change(
        doc.text(),
        [(
            completion.cursor,
            completion.cursor,
            Some(completion.text.as_str().into()),
        )]
        .into_iter(),
    )
    .with_selection(Selection::point(
        completion.cursor + completion.text.chars().count(),
    ));
    doc.apply(&transaction, view.id);
    doc.append_changes_to_history(view);

    // Servers can ask for a command to run after the insertion (e.g. telemetry).
    if let Some(command) = completion.command {
        let future = doc
            .language_servers()
            .find(|server| server.id() == completion.server)
            .and_then(|server| server.command(command));
        if let Some(future) = future {
            cx.jobs.callback(async move {
                if let Err(err) = future.await {
                    log::debug!("inline completion command failed: {err}");
                }
                Ok(job::Callback::Editor(Box::new(|_| {})))
            });
        }
    }
}

pub fn inline_completion_dismiss(cx: &mut Context) {
    let doc = doc_mut!(cx.editor);
    doc.inline_completions.clear();
}

/// Requests an inline completion now, whatever `auto-trigger` is set to.
pub fn inline_completion_trigger(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    helix_event::send_blocking(
        &cx.editor.handlers.inline_completion,
        helix_view::handlers::lsp::InlineCompletionEvent {
            doc: doc.id(),
            view: view.id,
            manual: true,
        },
    );
}

pub fn inline_completion_next(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    doc.inline_completions.cycle(view.id, true);
}

pub fn inline_completion_prev(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    doc.inline_completions.cycle(view.id, false);
}

// comments
type CommentTransactionFn = fn(
    line_token: Option<&str>,
    block_tokens: Option<&[BlockCommentToken]>,
    doc: &Rope,
    selection: &Selection,
) -> Transaction;

fn toggle_comments_impl(cx: &mut Context, comment_transaction: CommentTransactionFn) {
    let loader: &helix_core::syntax::Loader = &cx.editor.syn_loader.load();
    let (view, doc) = current!(cx.editor);
    let cursor = doc
        .selection(view.id)
        .primary()
        .cursor(doc.text().slice(..));
    let byte_pos = doc.text().char_to_byte(cursor);
    // Resolve the comment tokens from the enclosing injection layer that owns the comment,
    // not the innermost layer at the cursor. Prefer the innermost layer that defines
    // *line* comment tokens, falling back to the innermost layer with block tokens.
    let mut line_layer = None;
    let mut block_layer = None;
    if let Some(syntax) = doc.syntax() {
        for layer in syntax.layers_for_byte_range(byte_pos as u32, byte_pos as u32) {
            let language = syntax.layer(layer).language;
            let config = loader.language(language).config();
            if config.comment_tokens.is_some() {
                line_layer = Some(language);
            }
            if config.block_comment_tokens.is_some() {
                block_layer = Some(language);
            }
        }
    }
    let lang_config = line_layer
        .or(block_layer)
        .map(|language| &**loader.language(language).config())
        .or_else(|| doc.language_config());

    // Pick the token the cursor's line is already commented with (longest match, so `///` wins over `//`).
    // If the line isn't commented yet, fall back to the primary token for adding a comment.
    let cursor_line = doc.text().char_to_line(cursor);
    let line_token: Option<&str> = lang_config
        .and_then(|lc| lc.comment_tokens.as_ref())
        .and_then(|tokens| {
            comment::get_comment_token(doc.text().slice(..), tokens, cursor_line)
                .or_else(|| tokens.first().map(|token| token.as_str()))
        });
    let block_tokens: Option<&[BlockCommentToken]> = lang_config
        .and_then(|lc| lc.block_comment_tokens.as_ref())
        .map(|tc| &tc[..]);

    let transaction =
        comment_transaction(line_token, block_tokens, doc.text(), doc.selection(view.id));

    doc.apply(&transaction, view.id);
    exit_select_mode(cx);
}

/// commenting behavior:
/// 1. only line comment tokens -> line comment
/// 2. each line block commented -> uncomment all lines
/// 3. whole selection block commented -> uncomment selection
/// 4. all lines not commented and block tokens -> comment uncommented lines
/// 5. no comment tokens and not block commented -> line comment
fn toggle_comments(cx: &mut Context) {
    toggle_comments_impl(cx, |line_token, block_tokens, doc, selection| {
        let text = doc.slice(..);

        // only have line comment tokens
        if line_token.is_some() && block_tokens.is_none() {
            return comment::toggle_line_comments(doc, selection, line_token);
        }

        let split_lines = comment::split_lines_of_selection(text, selection);

        let default_block_tokens = &[BlockCommentToken::default()];
        let block_comment_tokens = block_tokens.unwrap_or(default_block_tokens);

        let (line_commented, line_comment_changes) =
            comment::find_block_comments(block_comment_tokens, text, &split_lines);

        // block commented by line would also be block commented so check this first
        if line_commented {
            return comment::create_block_comment_transaction(
                doc,
                &split_lines,
                line_commented,
                line_comment_changes,
            )
            .0;
        }

        let (block_commented, comment_changes) =
            comment::find_block_comments(block_comment_tokens, text, selection);

        // check if selection has block comments
        if block_commented {
            return comment::create_block_comment_transaction(
                doc,
                selection,
                block_commented,
                comment_changes,
            )
            .0;
        }

        // not commented and only have block comment tokens
        if line_token.is_none() && block_tokens.is_some() {
            return comment::create_block_comment_transaction(
                doc,
                &split_lines,
                line_commented,
                line_comment_changes,
            )
            .0;
        }

        // not block commented at all and don't have any tokens
        comment::toggle_line_comments(doc, selection, line_token)
    })
}

fn toggle_line_comments(cx: &mut Context) {
    toggle_comments_impl(cx, |line_token, block_tokens, doc, selection| {
        if line_token.is_none() && block_tokens.is_some() {
            let default_block_tokens = &[BlockCommentToken::default()];
            let block_comment_tokens = block_tokens.unwrap_or(default_block_tokens);
            comment::toggle_block_comments(
                doc,
                &comment::split_lines_of_selection(doc.slice(..), selection),
                block_comment_tokens,
            )
        } else {
            comment::toggle_line_comments(doc, selection, line_token)
        }
    });
}

fn toggle_block_comments(cx: &mut Context) {
    toggle_comments_impl(cx, |line_token, block_tokens, doc, selection| {
        if line_token.is_some() && block_tokens.is_none() {
            comment::toggle_line_comments(doc, selection, line_token)
        } else {
            let default_block_tokens = &[BlockCommentToken::default()];
            let block_comment_tokens = block_tokens.unwrap_or(default_block_tokens);
            comment::toggle_block_comments(doc, selection, block_comment_tokens)
        }
    });
}

fn rotate_selections(cx: &mut Context, direction: Direction) {
    let count = cx.count();
    let (view, doc) = current!(cx.editor);
    let mut selection = doc.selection(view.id).clone();
    let index = selection.primary_index();
    let len = selection.len();
    selection.set_primary_index(match direction {
        Direction::Forward => (index + count) % len,
        Direction::Backward => (index + (len.saturating_sub(count) % len)) % len,
    });
    doc.set_selection(view.id, selection);
}
fn rotate_selections_forward(cx: &mut Context) {
    rotate_selections(cx, Direction::Forward)
}
fn rotate_selections_backward(cx: &mut Context) {
    rotate_selections(cx, Direction::Backward)
}

fn rotate_selections_first(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let mut selection = doc.selection(view.id).clone();
    selection.set_primary_index(0);
    doc.set_selection(view.id, selection);
}

fn rotate_selections_last(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let mut selection = doc.selection(view.id).clone();
    let len = selection.len();
    selection.set_primary_index(len - 1);
    doc.set_selection(view.id, selection);
}

#[derive(Debug)]
enum ReorderStrategy {
    RotateForward,
    RotateBackward,
    Reverse,
}

fn reorder_selection_contents(cx: &mut Context, strategy: ReorderStrategy) {
    let count = cx.count;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);

    let selection = doc.selection(view.id);

    let mut ranges: Vec<_> = selection
        .slices(text)
        .map(|fragment| fragment.chunks().collect())
        .collect();

    let rotate_by = count.map_or(1, |count| count.get().min(ranges.len()));

    let primary_index = match strategy {
        ReorderStrategy::RotateForward => {
            ranges.rotate_right(rotate_by);
            // Like `usize::wrapping_add`, but provide a custom range from `0` to `ranges.len()`
            (selection.primary_index() + ranges.len() + rotate_by) % ranges.len()
        }
        ReorderStrategy::RotateBackward => {
            ranges.rotate_left(rotate_by);
            // Like `usize::wrapping_sub`, but provide a custom range from `0` to `ranges.len()`
            (selection.primary_index() + ranges.len() - rotate_by) % ranges.len()
        }
        ReorderStrategy::Reverse => {
            if rotate_by.is_multiple_of(2) {
                // nothing changed, if we reverse something an even
                // amount of times, the output will be the same
                return;
            }
            ranges.reverse();
            // -1 to turn 1-based len into 0-based index
            (ranges.len() - 1) - selection.primary_index()
        }
    };

    let transaction = Transaction::change(
        doc.text(),
        selection
            .ranges()
            .iter()
            .zip(ranges)
            .map(|(range, fragment)| (range.from(), range.to(), Some(fragment))),
    );

    doc.set_selection(
        view.id,
        Selection::new(selection.ranges().into(), primary_index),
    );
    doc.apply(&transaction, view.id);
}

fn rotate_selection_contents_forward(cx: &mut Context) {
    reorder_selection_contents(cx, ReorderStrategy::RotateForward)
}
fn rotate_selection_contents_backward(cx: &mut Context) {
    reorder_selection_contents(cx, ReorderStrategy::RotateBackward)
}
fn reverse_selection_contents(cx: &mut Context) {
    reorder_selection_contents(cx, ReorderStrategy::Reverse)
}

// tree sitter node selection

fn expand_selection(cx: &mut Context) {
    let motion = |editor: &mut Editor| {
        let (view, doc) = current!(editor);

        if let Some(syntax) = doc.syntax() {
            let text = doc.text().slice(..);

            let current_selection = doc.selection(view.id);
            let selection = object::expand_selection(syntax, text, current_selection.clone());

            // check if selection is different from the last one
            if *current_selection != selection {
                // save current selection so it can be restored using shrink_selection
                view.object_selections
                    .push(((doc.id(), doc.version()), current_selection.clone()));

                doc.set_selection(view.id, selection);
            }
        }
    };
    cx.editor.apply_motion(motion);
}

fn shrink_selection(cx: &mut Context) {
    let motion = |editor: &mut Editor| {
        let (view, doc) = current!(editor);
        let current_selection = doc.selection(view.id);
        // try to restore previous selection unless stale
        if let Some((key, prev_selection)) = view.object_selections.pop() {
            if key == (doc.id(), doc.version()) && current_selection.contains(&prev_selection) {
                doc.set_selection(view.id, prev_selection);
                return;
            } else {
                // clear existing selection as they can't be shrunk to anyway
                view.object_selections.clear();
            }
        }
        // if not previous selection, shrink to first child
        if let Some(syntax) = doc.syntax() {
            let text = doc.text().slice(..);
            let selection = object::shrink_selection(syntax, text, current_selection.clone());
            doc.set_selection(view.id, selection);
        }
    };
    cx.editor.apply_motion(motion);
}

fn select_sibling_impl<F>(cx: &mut Context, sibling_fn: F)
where
    F: Fn(&helix_core::Syntax, RopeSlice, Selection) -> Selection + 'static,
{
    let motion = move |editor: &mut Editor| {
        let (view, doc) = current!(editor);

        if let Some(syntax) = doc.syntax() {
            let text = doc.text().slice(..);
            let current_selection = doc.selection(view.id);
            let selection = sibling_fn(syntax, text, current_selection.clone());
            doc.set_selection(view.id, selection);
        }
    };
    cx.editor.apply_motion(motion);
}

fn select_next_sibling(cx: &mut Context) {
    select_sibling_impl(cx, object::select_next_sibling)
}

fn select_prev_sibling(cx: &mut Context) {
    select_sibling_impl(cx, object::select_prev_sibling)
}

fn move_node_bound_impl(cx: &mut Context, dir: Direction, movement: Movement) {
    let motion = move |editor: &mut Editor| {
        let (view, doc) = current!(editor);

        if let Some(syntax) = doc.syntax() {
            let text = doc.text().slice(..);
            let current_selection = doc.selection(view.id);

            let selection = movement::move_parent_node_end(
                syntax,
                text,
                current_selection.clone(),
                dir,
                movement,
            );

            doc.set_selection(view.id, selection);
        }
    };

    cx.editor.apply_motion(motion);
}

pub fn move_parent_node_end(cx: &mut Context) {
    move_node_bound_impl(cx, Direction::Forward, Movement::Move)
}

pub fn move_parent_node_start(cx: &mut Context) {
    move_node_bound_impl(cx, Direction::Backward, Movement::Move)
}

pub fn extend_parent_node_end(cx: &mut Context) {
    move_node_bound_impl(cx, Direction::Forward, Movement::Extend)
}

pub fn extend_parent_node_start(cx: &mut Context) {
    move_node_bound_impl(cx, Direction::Backward, Movement::Extend)
}

fn select_all_impl<F>(editor: &mut Editor, select_fn: F)
where
    F: Fn(&Syntax, RopeSlice, Selection) -> Selection,
{
    let (view, doc) = current!(editor);

    if let Some(syntax) = doc.syntax() {
        let text = doc.text().slice(..);
        let current_selection = doc.selection(view.id);
        let selection = select_fn(syntax, text, current_selection.clone());
        doc.set_selection(view.id, selection);
    }
}

fn select_all_siblings(cx: &mut Context) {
    let motion = |editor: &mut Editor| {
        select_all_impl(editor, object::select_all_siblings);
    };

    cx.editor.apply_motion(motion);
}

fn select_all_children(cx: &mut Context) {
    let motion = |editor: &mut Editor| {
        select_all_impl(editor, object::select_all_children);
    };

    cx.editor.apply_motion(motion);
}

fn match_brackets(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let is_select = cx.editor.mode == Mode::Select;
    let text = doc.text();
    let text_slice = text.slice(..);

    let selection = doc.selection(view.id).clone().transform(|range| {
        let pos = range.cursor(text_slice);
        if let Some(matched_pos) = doc.syntax().map_or_else(
            || match_brackets::find_matching_bracket_plaintext(text.slice(..), pos),
            |syntax| match_brackets::find_matching_bracket_fuzzy(syntax, text.slice(..), pos),
        ) {
            range.put_cursor(text_slice, matched_pos, is_select)
        } else {
            range
        }
    });

    doc.set_selection(view.id, selection);
}

//

fn jump_forward(cx: &mut Context) {
    cx.editor.jump_forward(cx.editor.tree.focus, cx.count());
}

fn jump_backward(cx: &mut Context) {
    cx.editor.jump_backward(cx.editor.tree.focus, cx.count());
}

fn save_selection(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    push_jump(view, doc);
    cx.editor.set_status("Selection saved to jumplist");
}

fn rotate_view(cx: &mut Context) {
    cx.editor.focus_next()
}

fn rotate_view_reverse(cx: &mut Context) {
    cx.editor.focus_prev()
}

fn jump_view_right(cx: &mut Context) {
    jump_view(cx, tree::Direction::Right)
}

fn jump_view_left(cx: &mut Context) {
    jump_view(cx, tree::Direction::Left)
}

fn jump_view_up(cx: &mut Context) {
    jump_view(cx, tree::Direction::Up)
}

fn jump_view_down(cx: &mut Context) {
    jump_view(cx, tree::Direction::Down)
}

/// Moves the focus to the view in `direction`, or past the last view to a panel: the pinned
/// explorer on its side, the quickfix panel under the bottom view (the panel itself handles
/// the keys that leave it, see `Picker::handle_docked_event`). From the explorer, the
/// direction away from its edge goes back to the code.
fn jump_view(cx: &mut Context, direction: tree::Direction) {
    use tree::Direction;
    let editor = &mut *cx.editor;
    let explorer = ui::explorer::pinned_direction(editor);
    if editor.explorer_panel.focused {
        let away = match explorer {
            Some(Direction::Left) => Some(Direction::Right),
            Some(Direction::Right) => Some(Direction::Left),
            _ => None,
        };
        if away == Some(direction) {
            editor.explorer_panel.focused = false;
            editor.quickfix_panel.focused = false;
        }
        return;
    }
    if editor
        .tree
        .find_split_in_direction(editor.tree.focus, direction)
        .is_none()
    {
        if direction == Direction::Down && editor.quickfix_panel.visible {
            ui::quickfix::focus(editor);
            return;
        }
        if explorer == Some(direction) {
            ui::explorer::focus(editor);
            return;
        }
    }
    editor.focus_direction(direction)
}

fn swap_view_right(cx: &mut Context) {
    cx.editor.swap_split_in_direction(tree::Direction::Right)
}

fn swap_view_left(cx: &mut Context) {
    cx.editor.swap_split_in_direction(tree::Direction::Left)
}

fn swap_view_up(cx: &mut Context) {
    cx.editor.swap_split_in_direction(tree::Direction::Up)
}

fn swap_view_down(cx: &mut Context) {
    cx.editor.swap_split_in_direction(tree::Direction::Down)
}

fn transpose_view(cx: &mut Context) {
    cx.editor.transpose_view()
}

/// Open a new split in the given direction specified by the action.
///
/// Maintain the current view (both the cursor's position and view in document).
fn split(editor: &mut Editor, action: Action) {
    let (view, doc) = current!(editor);
    let id = doc.id();
    let selection = doc.selection(view.id).clone();
    let offset = doc.view_offset(view.id);
    let container = doc.fold_container(view.id).cloned();

    editor.switch(id, action);

    // match the selection in the previous view
    let (view, doc) = current!(editor);
    if let Some(container) = container {
        doc.insert_fold_container(view.id, container);
    }
    doc.set_selection(view.id, selection);
    // match the view scroll offset (switch doesn't handle this fully
    // since the selection is only matched after the split)
    doc.set_view_offset(view.id, offset);
}

fn hsplit(cx: &mut Context) {
    split(cx.editor, Action::HorizontalSplit);
}

fn hsplit_new(cx: &mut Context) {
    cx.editor.new_file(Action::HorizontalSplit);
}

fn vsplit(cx: &mut Context) {
    split(cx.editor, Action::VerticalSplit);
}

fn vsplit_new(cx: &mut Context) {
    cx.editor.new_file(Action::VerticalSplit);
}

fn wclose(cx: &mut Context) {
    if cx.editor.tree.views().count() == 1 {
        if let Err(err) = typed::buffers_remaining_impl(cx.editor) {
            cx.editor.set_error(err.to_string());
            return;
        }
    }
    let view_id = view!(cx.editor).id;
    // close current split
    cx.editor.close(view_id);
}

fn tab_new(cx: &mut Context) {
    let doc_id = doc!(cx.editor).id();
    cx.editor.new_tab(doc_id);
}

fn tab_close(cx: &mut Context) {
    if let Err(err) = cx.editor.close_tab() {
        cx.editor.set_error(err);
    }
}

fn tab_next(cx: &mut Context) {
    let count = cx.editor.tree.tab_count();
    let next = (cx.editor.tree.active_tab() + cx.count()) % count;
    cx.editor.switch_tab(next);
}

fn tab_previous(cx: &mut Context) {
    let count = cx.editor.tree.tab_count();
    let back = cx.count() % count;
    let previous = (cx.editor.tree.active_tab() + count - back) % count;
    cx.editor.switch_tab(previous);
}

fn wonly(cx: &mut Context) {
    let views = cx
        .editor
        .tree
        .views()
        .map(|(v, focus)| (v.id, focus))
        .collect::<Vec<_>>();
    for (view_id, focus) in views {
        if !focus {
            cx.editor.close(view_id);
        }
    }
}

fn select_register(cx: &mut Context) {
    cx.editor.autoinfo = Some(Info::from_registers(
        "Select register",
        &cx.editor.registers,
    ));
    cx.on_next_key(move |cx, event| {
        cx.editor.autoinfo = None;
        if let Some(ch) = event.unmodified_char() {
            cx.editor.selected_register = Some(ch);
        }
    })
}

fn insert_register(cx: &mut Context) {
    // TODO: count is reset to 1 before next key so we move it into the closure here.
    // Would be nice to carry over.
    let count = cx.count();
    cx.editor.autoinfo = Some(Info::from_registers(
        "Insert register",
        &cx.editor.registers,
    ));
    cx.on_next_key(move |cx, event| {
        cx.editor.autoinfo = None;
        if let Some(ch) = event.unmodified_char() {
            cx.register = Some(ch);
            paste(
                cx.editor,
                cx.register
                    .unwrap_or(cx.editor.config().default_yank_register),
                Paste::Cursor,
                count,
            );
        }
    })
}

fn copy_between_registers(cx: &mut Context) {
    cx.editor.autoinfo = Some(Info::from_registers(
        "Copy from register",
        &cx.editor.registers,
    ));
    cx.on_next_key(move |cx, event| {
        cx.editor.autoinfo = None;

        let Some(source) = event.unmodified_char() else {
            return;
        };

        let Some(values) = cx.editor.registers.read(source, cx.editor) else {
            cx.editor.set_error(format!("register {source} is empty"));
            return;
        };
        let values: Vec<_> = values.map(|value| value.to_string()).collect();

        cx.editor.autoinfo = Some(Info::from_registers(
            "Copy into register",
            &cx.editor.registers,
        ));
        cx.on_next_key(move |cx, event| {
            cx.editor.autoinfo = None;

            let Some(dest) = event.unmodified_char() else {
                return;
            };

            let n_values = values.len();
            match cx.editor.registers.write(dest, values) {
                Ok(_) => cx.editor.set_status(format!(
                    "yanked {n_values} value{} from register {source} to {dest}",
                    if n_values == 1 { "" } else { "s" }
                )),
                Err(err) => cx.editor.set_error(err.to_string()),
            }
        });
    });
}

fn align_view_top(cx: &mut Context) {
    smoothly(cx, |cx| {
        let (view, doc) = current!(cx.editor);
        align_view(doc, view, Align::Top);
    });
}

fn align_view_center(cx: &mut Context) {
    smoothly(cx, |cx| {
        let (view, doc) = current!(cx.editor);
        align_view(doc, view, Align::Center);
    });
}

fn align_view_bottom(cx: &mut Context) {
    smoothly(cx, |cx| {
        let (view, doc) = current!(cx.editor);
        align_view(doc, view, Align::Bottom);
    });
}

fn align_view_middle(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let inner_width = view.inner_width(doc);
    let text_fmt = doc.text_format(inner_width, None);
    // there is no horizontal position when softwrap is enabled
    if text_fmt.soft_wrap {
        return;
    }
    let doc_text = doc.text().slice(..);
    let pos = doc.selection(view.id).primary().cursor(doc_text);
    let pos = visual_offset_from_block(
        doc_text,
        doc.view_offset(view.id).anchor,
        pos,
        &text_fmt,
        &view.text_annotations(doc, None),
    )
    .0;

    let mut offset = doc.view_offset(view.id);
    offset.horizontal_offset = pos
        .col
        .saturating_sub((view.inner_area(doc).width as usize) / 2);
    doc.set_view_offset(view.id, offset);
}

fn scroll_up(cx: &mut Context) {
    // (one row at a time does not animate: see `animate_scroll`)
    smoothly(cx, |cx| scroll(cx, cx.count(), Direction::Backward, false));
}

fn scroll_down(cx: &mut Context) {
    smoothly(cx, |cx| scroll(cx, cx.count(), Direction::Forward, false));
}

fn goto_ts_object_impl(cx: &mut Context, object: &'static str, direction: Direction) {
    let count = cx.count();
    let motion = move |editor: &mut Editor| {
        let (view, doc) = current!(editor);
        let loader = editor.syn_loader.load();
        if let Some(syntax) = doc.syntax() {
            let text = doc.text().slice(..);
            let annotations = view.text_annotations(doc, None);

            let selection = doc.selection(view.id).clone().transform(|range| {
                let new_range = movement::goto_treesitter_object(
                    text,
                    &annotations,
                    range,
                    object,
                    direction,
                    syntax,
                    &loader,
                    count,
                );

                if editor.mode == Mode::Select {
                    let head = if new_range.head < range.anchor {
                        new_range.anchor
                    } else {
                        new_range.head
                    };

                    Range::new(range.anchor, head)
                } else {
                    new_range.with_direction(direction)
                }
            });
            drop(annotations);

            push_jump(view, doc);
            doc.set_selection(view.id, selection);
        } else {
            editor.set_status("Syntax-tree is not available in current buffer");
        }
    };
    cx.editor.apply_motion(motion);
}

fn goto_next_function(cx: &mut Context) {
    goto_ts_object_impl(cx, "function", Direction::Forward)
}

fn goto_prev_function(cx: &mut Context) {
    goto_ts_object_impl(cx, "function", Direction::Backward)
}

fn goto_next_class(cx: &mut Context) {
    goto_ts_object_impl(cx, "class", Direction::Forward)
}

fn goto_prev_class(cx: &mut Context) {
    goto_ts_object_impl(cx, "class", Direction::Backward)
}

fn goto_next_parameter(cx: &mut Context) {
    goto_ts_object_impl(cx, "parameter", Direction::Forward)
}

fn goto_prev_parameter(cx: &mut Context) {
    goto_ts_object_impl(cx, "parameter", Direction::Backward)
}

fn goto_next_comment(cx: &mut Context) {
    goto_ts_object_impl(cx, "comment", Direction::Forward)
}

fn goto_prev_comment(cx: &mut Context) {
    goto_ts_object_impl(cx, "comment", Direction::Backward)
}

fn goto_next_test(cx: &mut Context) {
    goto_ts_object_impl(cx, "test", Direction::Forward)
}

fn goto_prev_test(cx: &mut Context) {
    goto_ts_object_impl(cx, "test", Direction::Backward)
}

fn goto_next_xml_element(cx: &mut Context) {
    goto_ts_object_impl(cx, "xml-element", Direction::Forward)
}

fn goto_prev_xml_element(cx: &mut Context) {
    goto_ts_object_impl(cx, "xml-element", Direction::Backward)
}

fn goto_next_entry(cx: &mut Context) {
    goto_ts_object_impl(cx, "entry", Direction::Forward)
}

fn goto_prev_entry(cx: &mut Context) {
    goto_ts_object_impl(cx, "entry", Direction::Backward)
}

fn select_textobject_inside_type(cx: &mut Context) {
    textobject_treesitter(cx, textobject::TextObject::Inside, "class");
}

fn select_textobject_around_type(cx: &mut Context) {
    textobject_treesitter(cx, textobject::TextObject::Around, "class");
}

fn select_textobject_inside_function(cx: &mut Context) {
    textobject_treesitter(cx, textobject::TextObject::Inside, "function");
}

fn select_textobject_around_function(cx: &mut Context) {
    textobject_treesitter(cx, textobject::TextObject::Around, "function");
}

fn select_textobject_inside_parameter(cx: &mut Context) {
    textobject_treesitter(cx, textobject::TextObject::Inside, "parameter");
}

fn select_textobject_around_parameter(cx: &mut Context) {
    textobject_treesitter(cx, textobject::TextObject::Around, "parameter");
}

fn select_textobject_inside_comment(cx: &mut Context) {
    textobject_treesitter(cx, textobject::TextObject::Inside, "comment");
}

fn select_textobject_around_comment(cx: &mut Context) {
    textobject_treesitter(cx, textobject::TextObject::Around, "comment");
}

fn select_textobject_inside_test(cx: &mut Context) {
    textobject_treesitter(cx, textobject::TextObject::Inside, "test");
}

fn select_textobject_around_test(cx: &mut Context) {
    textobject_treesitter(cx, textobject::TextObject::Around, "test");
}

fn select_textobject_inside_entry(cx: &mut Context) {
    textobject_treesitter(cx, textobject::TextObject::Inside, "entry");
}

fn select_textobject_around_entry(cx: &mut Context) {
    textobject_treesitter(cx, textobject::TextObject::Around, "entry");
}

fn select_textobject_inside_xml_element(cx: &mut Context) {
    textobject_treesitter(cx, textobject::TextObject::Inside, "xml-element");
}

fn select_textobject_around_xml_element(cx: &mut Context) {
    textobject_treesitter(cx, textobject::TextObject::Around, "xml-element");
}

fn range_contains_range(range: Range, other: Range) -> bool {
    range.from() <= other.from() && other.to() <= range.to()
}

fn select_all_treesitter_textobject_ranges(
    text: RopeSlice,
    range: Range,
    objtype: textobject::TextObject,
    obj_name: &str,
    syntax: Option<&Syntax>,
    loader: &helix_core::syntax::Loader,
) -> SmallVec<[Range; 1]> {
    let Some(syntax) = syntax else {
        return SmallVec::new();
    };

    let from = text.char_to_byte(range.from()) as u32;
    let to = text.char_to_byte(range.to()) as u32;
    let end = if to > from { to - 1 } else { to };
    let layer = syntax.layer_for_byte_range(from, end);
    let root = syntax.tree_for_byte_range(from, end).root_node();
    let Some(textobject_query) = loader.textobject_query(syntax.layer(layer).language) else {
        return SmallVec::new();
    };

    let capture_name = format!("{}.{}", obj_name, objtype);
    let Some(nodes) = textobject_query.capture_nodes(&capture_name, &root, text) else {
        return SmallVec::new();
    };

    nodes
        .filter_map(|node| {
            let start_byte = node.start_byte();
            let end_byte = node.end_byte();
            if start_byte > text.len_bytes() || end_byte > text.len_bytes() {
                return None;
            }

            let object_range =
                Range::new(text.byte_to_char(start_byte), text.byte_to_char(end_byte))
                    .with_direction(range.direction());

            range_contains_range(range, object_range).then_some(object_range)
        })
        .collect()
}

fn select_all_word_textobject_ranges(
    text: RopeSlice,
    range: Range,
    objtype: textobject::TextObject,
    long: bool,
) -> SmallVec<[Range; 1]> {
    let mut ranges = SmallVec::new();
    let mut pos = range.from();

    while pos < range.to() {
        let object_range = textobject::textobject_word(text, Range::point(pos), objtype, 1, long)
            .with_direction(range.direction());

        // An object that ends at `pos` (a WORD found from the whitespace after it) was
        // taken already: taking it again would not move on, forever.
        if !object_range.is_empty()
            && object_range.to() > pos
            && range_contains_range(range, object_range)
        {
            ranges.push(object_range);
            pos = object_range.to();
        } else {
            pos = next_grapheme_boundary(text, pos);
        }
    }

    ranges
}

fn select_all_paragraph_textobject_ranges(
    text: RopeSlice,
    range: Range,
    objtype: textobject::TextObject,
) -> SmallVec<[Range; 1]> {
    let mut ranges = SmallVec::new();
    let mut pos = range.from();

    while pos < range.to() {
        let object_range = textobject::textobject_paragraph(text, Range::point(pos), objtype, 1)
            .with_direction(range.direction());

        // As for words: only an object past `pos` moves on.
        if !object_range.is_empty()
            && object_range.to() > pos
            && range_contains_range(range, object_range)
        {
            ranges.push(object_range);
            pos = object_range.to();
        } else {
            pos = next_grapheme_boundary(text, pos);
        }
    }

    ranges
}

fn select_all_textobjects_ranges(
    editor: &mut Editor,
    objtype: textobject::TextObject,
    ch: char,
) -> Result<Option<Selection>, ()> {
    let (view, doc) = current!(editor);
    let loader: &helix_core::syntax::Loader = &editor.syn_loader.load();
    let text = doc.text().slice(..);
    let selection = doc.selection(view.id).clone();
    let mut ranges = SmallVec::new();

    for range in selection {
        match ch {
            'w' => ranges.extend(select_all_word_textobject_ranges(
                text, range, objtype, false,
            )),
            'W' => ranges.extend(select_all_word_textobject_ranges(
                text, range, objtype, true,
            )),
            'p' => ranges.extend(select_all_paragraph_textobject_ranges(text, range, objtype)),
            't' => ranges.extend(select_all_treesitter_textobject_ranges(
                text,
                range,
                objtype,
                "class",
                doc.syntax(),
                loader,
            )),
            'f' => ranges.extend(select_all_treesitter_textobject_ranges(
                text,
                range,
                objtype,
                "function",
                doc.syntax(),
                loader,
            )),
            'a' => ranges.extend(select_all_treesitter_textobject_ranges(
                text,
                range,
                objtype,
                "parameter",
                doc.syntax(),
                loader,
            )),
            'c' => ranges.extend(select_all_treesitter_textobject_ranges(
                text,
                range,
                objtype,
                "comment",
                doc.syntax(),
                loader,
            )),
            'T' => ranges.extend(select_all_treesitter_textobject_ranges(
                text,
                range,
                objtype,
                "test",
                doc.syntax(),
                loader,
            )),
            'e' => ranges.extend(select_all_treesitter_textobject_ranges(
                text,
                range,
                objtype,
                "entry",
                doc.syntax(),
                loader,
            )),
            'x' => ranges.extend(select_all_treesitter_textobject_ranges(
                text,
                range,
                objtype,
                "xml-element",
                doc.syntax(),
                loader,
            )),
            'g' => {
                let Some(diff_handle) = doc.diff_handle() else {
                    editor.set_status("Diff is not available in current buffer");
                    return Err(());
                };
                let diff = diff_handle.load();
                ranges.extend((0..diff.len()).filter_map(|idx| {
                    let hunk_range =
                        hunk_range(diff.nth_hunk(idx), text).with_direction(range.direction());
                    range_contains_range(range, hunk_range).then_some(hunk_range)
                }));
            }
            'd' => {
                ranges.extend(doc.diagnostics().iter().filter_map(|diagnostic| {
                    let diagnostic_range = Range::new(diagnostic.range.start, diagnostic.range.end)
                        .with_direction(range.direction());
                    range_contains_range(range, diagnostic_range).then_some(diagnostic_range)
                }));
            }
            _ => {}
        }
    }

    Ok((!ranges.is_empty()).then(|| Selection::new(ranges, 0)))
}

fn select_all_textobjects(cx: &mut Context, objtype: textobject::TextObject) {
    cx.on_next_key(move |cx, event| {
        cx.editor.autoinfo = None;
        let Some(ch) = event.char() else {
            return;
        };

        match select_all_textobjects_ranges(cx.editor, objtype, ch) {
            Ok(Some(selection)) => {
                let (view, doc) = current!(cx.editor);
                doc.set_selection(view.id, selection);
            }
            Ok(None) => cx.editor.set_error("nothing selected"),
            Err(()) => {}
        }
    });

    let title = match objtype {
        textobject::TextObject::Inside => "Select all inside",
        textobject::TextObject::Around => "Select all around",
        _ => return,
    };
    let help_text = [
        ("w", "Word"),
        ("W", "WORD"),
        ("p", "Paragraph"),
        ("t", "Type definition (tree-sitter)"),
        ("f", "Function (tree-sitter)"),
        ("a", "Argument/parameter (tree-sitter)"),
        ("c", "Comment (tree-sitter)"),
        ("T", "Test (tree-sitter)"),
        ("e", "Data structure entry (tree-sitter)"),
        ("g", "Change"),
        ("d", "Diagnostic"),
        ("x", "(X)HTML element (tree-sitter)"),
    ];
    cx.editor.autoinfo = Some(Info::new(title, &help_text));
}

fn select_all_textobjects_around(cx: &mut Context) {
    select_all_textobjects(cx, textobject::TextObject::Around);
}

fn select_all_textobjects_inner(cx: &mut Context) {
    select_all_textobjects(cx, textobject::TextObject::Inside);
}

fn textobject_treesitter(
    cx: &mut Context,
    obj_type: textobject::TextObject,
    object_name: &'static str,
) {
    let count = cx.count();
    let motion = move |editor: &mut Editor| {
        let (view, doc) = current!(editor);
        let Some(syntax) = doc.syntax() else {
            editor.set_status("Syntax information is not available in current buffer");
            return;
        };
        let loader = editor.syn_loader.load();
        let text = doc.text().slice(..);
        let selection = doc.selection(view.id).clone().transform(|range| {
            textobject::textobject_treesitter(
                text,
                range,
                obj_type,
                object_name,
                syntax,
                &loader,
                count,
            )
        });
        doc.set_selection(view.id, selection);
    };
    cx.editor.apply_motion(motion);
}

fn select_textobject_inside_indentation(cx: &mut Context) {
    textobject_indentation(cx, textobject::TextObject::Inside);
}

fn select_textobject_around_indentation(cx: &mut Context) {
    textobject_indentation(cx, textobject::TextObject::Around);
}

fn textobject_indentation(cx: &mut Context, textobject: textobject::TextObject) {
    let count = cx.count();
    let motion = move |editor: &mut Editor| {
        let (view, doc) = current!(editor);
        let text = doc.text().slice(..);
        let tab_width = doc.tab_width();
        let selection = doc.selection(view.id).clone().transform(|range| {
            textobject::textobject_indentation(text, range, textobject, count, tab_width)
        });
        doc.set_selection(view.id, selection);
    };
    cx.editor.apply_motion(motion);
}

fn select_textobject_inside_paragraph(cx: &mut Context) {
    textobject_paragraph(cx, textobject::TextObject::Inside);
}

fn select_textobject_around_paragraph(cx: &mut Context) {
    textobject_paragraph(cx, textobject::TextObject::Around);
}

fn textobject_paragraph(cx: &mut Context, textobject: textobject::TextObject) {
    let count = cx.count();
    let motion = move |editor: &mut Editor| {
        let (view, doc) = current!(editor);
        let text = doc.text().slice(..);
        let selection = doc
            .selection(view.id)
            .clone()
            .transform(|range| textobject::textobject_paragraph(text, range, textobject, count));
        doc.set_selection(view.id, selection);
    };
    cx.editor.apply_motion(motion);
}

fn select_textobject_inside_closest_surrounding_pair(cx: &mut Context) {
    textobject_closest_surrounding_pair(cx, textobject::TextObject::Inside);
}

fn select_textobject_around_closest_surrounding_pair(cx: &mut Context) {
    textobject_closest_surrounding_pair(cx, textobject::TextObject::Around);
}

fn textobject_closest_surrounding_pair(cx: &mut Context, textobject: textobject::TextObject) {
    let count = cx.count();
    let motion = move |editor: &mut Editor| {
        let (view, doc) = current!(editor);
        let text = doc.text().slice(..);
        let syntax = doc.syntax();
        let selection = doc.selection(view.id).clone().transform(|range| {
            textobject::textobject_pair_surround_closest(syntax, text, range, textobject, count)
        });
        doc.set_selection(view.id, selection);
    };
    cx.editor.apply_motion(motion);
}

fn select_textobject_inside_word(cx: &mut Context) {
    textobject_word(cx, textobject::TextObject::Inside, false);
}

fn select_textobject_around_word(cx: &mut Context) {
    textobject_word(cx, textobject::TextObject::Around, false);
}

#[allow(non_snake_case)]
fn select_textobject_inside_WORD(cx: &mut Context) {
    textobject_word(cx, textobject::TextObject::Inside, true);
}

#[allow(non_snake_case)]
fn select_textobject_around_WORD(cx: &mut Context) {
    textobject_word(cx, textobject::TextObject::Around, true);
}

fn textobject_word(cx: &mut Context, textobject: textobject::TextObject, longword: bool) {
    let count = cx.count();
    let motion = move |editor: &mut Editor| {
        let (view, doc) = current!(editor);
        let text = doc.text().slice(..);
        let selection = doc.selection(view.id).clone().transform(|range| {
            textobject::textobject_word(text, range, textobject, count, longword)
        });
        doc.set_selection(view.id, selection);
    };
    cx.editor.apply_motion(motion);
}

fn select_textobject_inside_change(cx: &mut Context) {
    textobject_change(cx);
}

fn select_textobject_around_change(cx: &mut Context) {
    textobject_change(cx);
}

fn textobject_change(cx: &mut Context) {
    let motion = move |editor: &mut Editor| {
        let (view, doc) = current!(editor);
        let Some(diff_handle) = doc.diff_handle() else {
            editor.set_status("Diff is not available in current buffer");
            return;
        };
        let diff = diff_handle.load();
        let text = doc.text().slice(..);
        let selection = doc.selection(view.id).clone().transform(|range| {
            let line = range.cursor_line(text);
            let hunk_idx = if let Some(hunk_idx) = diff.hunk_at(line as u32, false) {
                hunk_idx
            } else {
                return range;
            };
            let hunk = diff.nth_hunk(hunk_idx).after;

            let start = text.line_to_char(hunk.start as usize);
            let end = text.line_to_char(hunk.end as usize);
            Range::new(start, end).with_direction(range.direction())
        });
        drop(diff);
        doc.set_selection(view.id, selection);
    };
    cx.editor.apply_motion(motion);
}

fn select_textobject_inside_surrounding_pair(cx: &mut Context, ch: char) {
    textobject_surrounding_pair(cx, textobject::TextObject::Inside, ch, None);
}

fn select_textobject_around_surrounding_pair(cx: &mut Context, ch: char) {
    textobject_surrounding_pair(cx, textobject::TextObject::Around, ch, None);
}

fn select_textobject_inside_prev_pair(cx: &mut Context, ch: char) {
    textobject_surrounding_pair(
        cx,
        textobject::TextObject::Inside,
        ch,
        Some(Direction::Backward),
    );
}

fn select_textobject_inside_next_pair(cx: &mut Context, ch: char) {
    textobject_surrounding_pair(
        cx,
        textobject::TextObject::Inside,
        ch,
        Some(Direction::Forward),
    );
}

fn textobject_surrounding_pair(
    cx: &mut Context,
    textobject: textobject::TextObject,
    pair_char: char,
    direction: Option<Direction>,
) {
    if pair_char.is_ascii_alphanumeric() {
        return;
    }

    let count = cx.count();
    let motion = move |editor: &mut Editor| {
        let (view, doc) = current!(editor);
        let text = doc.text().slice(..);
        let syntax = doc.syntax();
        let selection = doc.selection(view.id).clone().transform(|range| {
            let find_type = match direction {
                None => FindType::Surround,
                Some(Direction::Forward) => FindType::Next,
                Some(Direction::Backward) => FindType::Prev,
            };
            let mut range = textobject::textobject_pair_surround(
                syntax, text, range, textobject, pair_char, find_type, count,
            );
            if let Some(direction) = direction {
                range = range.with_direction(direction);
            }
            range
        });
        doc.set_selection(view.id, selection);
    };
    cx.editor.apply_motion(motion);
}

static SURROUND_HELP_TEXT: [(&str, &str); 6] = [
    ("m", "Nearest matching pair"),
    ("( or )", "Parentheses"),
    ("{ or }", "Curly braces"),
    ("< or >", "Angled brackets"),
    ("[ or ]", "Square brackets"),
    (" ", "... or any character"),
];

fn surround_add(cx: &mut Context) {
    cx.on_next_key(move |cx, event| {
        cx.editor.autoinfo = None;
        let (view, doc) = current!(cx.editor);
        // surround_len is the number of new characters being added.
        let (open, close, surround_len) = match event.char() {
            Some(ch) => {
                let (o, c) = match_brackets::get_pair(ch);
                let mut open = Tendril::new();
                open.push(o);
                let mut close = Tendril::new();
                close.push(c);
                (open, close, 2)
            }
            None if event.code == KeyCode::Enter => (
                doc.line_ending.as_str().into(),
                doc.line_ending.as_str().into(),
                2 * doc.line_ending.len_chars(),
            ),
            None => return,
        };

        let selection = doc.selection(view.id);
        let mut changes = Vec::with_capacity(selection.len() * 2);
        let mut ranges = SmallVec::with_capacity(selection.len());
        let mut offs = 0;

        for range in selection.iter() {
            changes.push((range.from(), range.from(), Some(open.clone())));
            changes.push((range.to(), range.to(), Some(close.clone())));

            ranges.push(
                Range::new(offs + range.from(), offs + range.to() + surround_len)
                    .with_direction(range.direction()),
            );

            offs += surround_len;
        }

        let transaction = Transaction::change(doc.text(), changes.into_iter())
            .with_selection(Selection::new(ranges, selection.primary_index()));
        doc.apply(&transaction, view.id);
        exit_select_mode(cx);
    });

    cx.editor.autoinfo = Some(Info::new(
        "Surround selections with",
        &SURROUND_HELP_TEXT[1..],
    ));
}

fn surround_replace(cx: &mut Context) {
    let count = cx.count();
    cx.on_next_key(move |cx, event| {
        cx.editor.autoinfo = None;
        let surround_ch = match event.char() {
            Some('m') => None, // m selects the closest surround pair
            Some(ch) => Some(ch),
            None => return,
        };
        let (view, doc) = current!(cx.editor);
        let text = doc.text().slice(..);
        let selection = doc.selection(view.id);

        let change_pos =
            match surround::get_surround_pos(doc.syntax(), text, selection, surround_ch, count) {
                Ok(c) => c,
                Err(err) => {
                    cx.editor.set_error(err.to_string());
                    return;
                }
            };

        let selection = selection.clone();
        let ranges: SmallVec<[Range; 1]> = change_pos.iter().map(|&p| Range::point(p)).collect();
        doc.set_selection(
            view.id,
            Selection::new(ranges, selection.primary_index() * 2),
        );

        cx.on_next_key(move |cx, event| {
            cx.editor.autoinfo = None;
            let (view, doc) = current!(cx.editor);
            let to = match event.char() {
                Some(to) => to,
                None => return doc.set_selection(view.id, selection),
            };
            let (open, close) = match_brackets::get_pair(to);

            // the changeset has to be sorted to allow nested surrounds
            let mut sorted_pos: Vec<(usize, char)> = Vec::new();
            for p in change_pos.chunks(2) {
                sorted_pos.push((p[0], open));
                sorted_pos.push((p[1], close));
            }
            sorted_pos.sort_unstable();

            let transaction = Transaction::change(
                doc.text(),
                sorted_pos.iter().map(|&pos| {
                    let mut t = Tendril::new();
                    t.push(pos.1);
                    (pos.0, pos.0 + 1, Some(t))
                }),
            );
            doc.set_selection(view.id, selection);
            doc.apply(&transaction, view.id);
            exit_select_mode(cx);
        });

        cx.editor.autoinfo = Some(Info::new(
            "Replace with a pair of",
            &SURROUND_HELP_TEXT[1..],
        ));
    });

    cx.editor.autoinfo = Some(Info::new(
        "Replace surrounding pair of",
        &SURROUND_HELP_TEXT,
    ));
}

fn surround_delete(cx: &mut Context) {
    let count = cx.count();
    cx.on_next_key(move |cx, event| {
        cx.editor.autoinfo = None;
        let surround_ch = match event.char() {
            Some('m') => None, // m selects the closest surround pair
            Some(ch) => Some(ch),
            None => return,
        };
        let (view, doc) = current!(cx.editor);
        let text = doc.text().slice(..);
        let selection = doc.selection(view.id);

        let mut change_pos =
            match surround::get_surround_pos(doc.syntax(), text, selection, surround_ch, count) {
                Ok(c) => c,
                Err(err) => {
                    cx.editor.set_error(err.to_string());
                    return;
                }
            };
        change_pos.sort_unstable(); // the changeset has to be sorted to allow nested surrounds
        let transaction =
            Transaction::change(doc.text(), change_pos.into_iter().map(|p| (p, p + 1, None)));
        doc.apply(&transaction, view.id);
        exit_select_mode(cx);
    });

    cx.editor.autoinfo = Some(Info::new("Delete surrounding pair of", &SURROUND_HELP_TEXT));
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ShellBehavior {
    Replace,
    Ignore,
    Insert,
    Append,
}

fn shell_pipe(cx: &mut Context) {
    shell_prompt_for_behavior(cx, "pipe:".into(), ShellBehavior::Replace);
}

fn shell_pipe_to(cx: &mut Context) {
    shell_prompt_for_behavior(cx, "pipe-to:".into(), ShellBehavior::Ignore);
}

fn shell_insert_output(cx: &mut Context) {
    shell_prompt_for_behavior(cx, "insert-output:".into(), ShellBehavior::Insert);
}

fn shell_append_output(cx: &mut Context) {
    shell_prompt_for_behavior(cx, "append-output:".into(), ShellBehavior::Append);
}

fn shell_keep_pipe(cx: &mut Context) {
    shell_prompt(cx, "keep-pipe:".into(), |cx, args| {
        let shell = cx.editor.config().shell.clone();
        let cmd = args.join(" ");
        let (view, doc) = current!(cx.editor);
        let (doc_id, view_id, version) = (doc.id(), view.id, doc.version());
        let selection = doc.selection(view.id);
        let old_index = selection.primary_index();
        let text = doc.text().slice(..);
        let inputs: Vec<(Range, Rope)> = selection
            .ranges()
            .iter()
            .map(|range| (*range, range.slice(text).into()))
            .collect();

        // Held until the commands exit (see `run_shell_job`).
        let guard = ShellJobGuard::new();
        let job = async move {
            let mut kept = Vec::with_capacity(inputs.len());
            for (i, (range, input)) in inputs.into_iter().enumerate() {
                match shell_impl_async(&shell, &cmd, Some(input)).await {
                    Ok(_) => kept.push((i, range)),
                    Err(err) => log::debug!("Shell command failed: {}", err),
                }
            }
            let call: job::Callback = Callback::Editor(Box::new(move |editor| {
                let _guard = guard;
                let Some(doc) = editor.documents.get_mut(&doc_id) else {
                    return;
                };
                if doc.version() != version || !doc.selections().contains_key(&view_id) {
                    editor.set_error("keep-pipe discarded: the document changed");
                    return;
                }
                if kept.is_empty() {
                    editor.set_error("No selections remaining");
                    return;
                }
                let index = kept
                    .iter()
                    .position(|(i, _)| *i >= old_index)
                    .unwrap_or(kept.len() - 1);
                let ranges: SmallVec<[Range; 1]> =
                    kept.into_iter().map(|(_, range)| range).collect();
                doc.set_selection(view_id, Selection::new(ranges, index));
            }));
            Ok(call)
        };
        run_shell_job(cx, job);
    });
}

async fn shell_impl_async(
    shell: &[String],
    cmd: &str,
    input: Option<Rope>,
) -> anyhow::Result<Tendril> {
    use std::process::Stdio;
    use tokio::process::Command;
    ensure!(!shell.is_empty(), "No shell set");

    let mut process = Command::new(&shell[0]);
    process
        .args(&shell[1..])
        .arg(cmd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if input.is_some() || cfg!(windows) {
        process.stdin(Stdio::piped());
    } else {
        process.stdin(Stdio::null());
    }

    let mut process = match process.spawn() {
        Ok(process) => process,
        Err(e) => {
            log::error!("Failed to start shell: {}", e);
            return Err(e.into());
        }
    };
    let output = if let Some(mut stdin) = process.stdin.take() {
        let input_task = tokio::spawn(async move {
            if let Some(input) = input {
                helix_view::document::to_writer(&mut stdin, (encoding::UTF_8, false), &input)
                    .await?;
            }
            anyhow::Ok(())
        });
        let (output, _) = tokio::join! {
            process.wait_with_output(),
            input_task,
        };
        output?
    } else {
        // Process has no stdin, so we just take the output
        process.wait_with_output().await?
    };

    let output = if !output.status.success() {
        if output.stderr.is_empty() {
            match output.status.code() {
                Some(exit_code) => bail!("Shell command failed: status {}", exit_code),
                None => bail!("Shell command failed"),
            }
        }
        String::from_utf8_lossy(&output.stderr)
        // Prioritize `stderr` output over `stdout`
    } else if !output.stderr.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        log::debug!("Command printed to stderr: {stderr}");
        stderr
    } else {
        String::from_utf8_lossy(&output.stdout)
    };

    Ok(Tendril::from(output))
}

/// Number of shell commands running in the background (and not applied yet).
static SHELL_JOBS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Counts a background shell command until it is dropped.
struct ShellJobGuard;

impl ShellJobGuard {
    fn new() -> Self {
        SHELL_JOBS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

impl Drop for ShellJobGuard {
    fn drop(&mut self) {
        SHELL_JOBS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Whether shell commands are still running; the integration tests wait for them.
#[cfg(feature = "integration")]
pub fn shell_jobs_running() -> bool {
    SHELL_JOBS.load(std::sync::atomic::Ordering::SeqCst) > 0
}

fn shell(cx: &mut compositor::Context, cmd: &str, behavior: &ShellBehavior) {
    let behavior = *behavior;
    let pipe = match behavior {
        ShellBehavior::Replace | ShellBehavior::Ignore => true,
        ShellBehavior::Insert | ShellBehavior::Append => false,
    };

    let shell = cx.editor.config().shell.clone();
    let cmd = cmd.to_owned();
    let (view, doc) = current!(cx.editor);
    let (doc_id, view_id, version) = (doc.id(), view.id, doc.version());
    let selection = doc.selection(view_id).clone();
    let text = doc.text().slice(..);
    // (input, whether the input ends with a newline) for every selection
    let inputs: Vec<(Rope, bool)> = selection
        .ranges()
        .iter()
        .map(|range| {
            let input = range.slice(text);
            (Rope::from(input), input.ends_with("\n"))
        })
        .collect();

    // the output takes the document's line endings
    let line_ending = doc.line_ending;

    // Held until the command exits (see `run_shell_job`); its output is applied as long
    // as the document did not change.
    let guard = ShellJobGuard::new();
    let job = async move {
        let mut outputs: Vec<Tendril> = Vec::with_capacity(inputs.len());
        let mut shared: Option<Tendril> = None;
        for (input, ends_with_newline) in inputs {
            if let Some(output) = &shared {
                outputs.push(output.clone());
                continue;
            }
            let mut output = shell_impl_async(&shell, &cmd, pipe.then_some(input)).await?;
            if !ends_with_newline && output.ends_with('\n') {
                output.pop();
                if output.ends_with('\r') {
                    output.pop();
                }
            }
            let output = Tendril::from(
                LINE_ENDING_REGEX
                    .replace_all(&output, line_ending.as_str())
                    .as_ref(),
            );
            if !pipe {
                shared = Some(output.clone());
            }
            outputs.push(output);
        }

        let call: job::Callback = Callback::Editor(Box::new(move |editor| {
            let _guard = guard;
            if !editor.documents.contains_key(&doc_id) || !editor.tree.contains(view_id) {
                return;
            }
            if doc!(editor, &doc_id).version() != version {
                editor.set_error("Shell command output discarded: the document changed");
                return;
            }
            apply_shell_output(editor, doc_id, view_id, &selection, outputs, behavior);
        }));
        Ok(call)
    };
    run_shell_job(cx, job);
}

/// Runs a shell command's `job` to the end on the editor's thread, as upstream Helix does:
/// until the command exits, the editor neither draws nor reads keys, so a program that takes
/// over the terminal (yazi, lazygit, fzf...) has it to itself, and keys typed meanwhile come
/// after the output. The terminal is given to the command meanwhile (normal screen and mode,
/// see `terminal_handover`), and the next frame claims it again. The job's callback is
/// applied right away when it only needs the editor, else next.
pub(crate) fn run_shell_job(
    cx: &mut compositor::Context,
    job: impl std::future::Future<Output = anyhow::Result<job::Callback>> + Send + 'static,
) {
    cx.editor.terminal_handover.release();
    match tokio::task::block_in_place(|| helix_lsp::block_on(job)) {
        Ok(job::Callback::Editor(apply)) => apply(cx.editor),
        result => cx.jobs.callback(async move { result }),
    }
}

/// Inserts the output of a shell command for each selection range.
fn apply_shell_output(
    editor: &mut Editor,
    doc_id: DocumentId,
    view_id: ViewId,
    selection: &Selection,
    outputs: Vec<Tendril>,
    behavior: ShellBehavior,
) {
    let scrolloff = editor.config().scrolloff;
    let doc = doc_mut!(editor, &doc_id);
    let view = view_mut!(editor, view_id);

    let mut changes = Vec::with_capacity(selection.len());
    let mut ranges = SmallVec::with_capacity(selection.len());
    let mut offset = 0isize;
    for (range, output) in selection.ranges().iter().zip(outputs) {
        let output_len = output.chars().count();

        let (from, to, deleted_len) = match behavior {
            ShellBehavior::Replace => (range.from(), range.to(), range.len()),
            ShellBehavior::Insert => (range.from(), range.from(), 0),
            ShellBehavior::Append => (range.to(), range.to(), 0),
            _ => (range.from(), range.from(), 0),
        };

        // These `usize`s cannot underflow because selection ranges cannot overlap.
        let anchor = to
            .checked_add_signed(offset)
            .expect("Selection ranges cannot overlap")
            .checked_sub(deleted_len)
            .expect("Selection ranges cannot overlap");
        let new_range = Range::new(anchor, anchor + output_len).with_direction(range.direction());
        ranges.push(new_range);
        offset = offset
            .checked_add_unsigned(output_len)
            .expect("Selection ranges cannot overlap")
            .checked_sub_unsigned(deleted_len)
            .expect("Selection ranges cannot overlap");

        changes.push((from, to, Some(output)));
    }

    if behavior != ShellBehavior::Ignore {
        let transaction = Transaction::change(doc.text(), changes.into_iter())
            .with_selection(Selection::new(ranges, selection.primary_index()));
        doc.apply(&transaction, view.id);
        doc.append_changes_to_history(view);
    }

    // after replace cursor may be out of bounds, do this to
    // make sure cursor is in view and update scroll as well
    view.ensure_cursor_in_view(doc, scrolloff);
}

fn shell_prompt<F>(cx: &mut Context, prompt: Cow<'static, str>, mut callback_fn: F)
where
    F: FnMut(&mut compositor::Context, Args) + 'static,
{
    use helix_view::editor::CmdlineStyle;

    let cmdline_style = cx.editor.config().cmdline.style;
    let completer = |editor: &Editor, input: &str| {
        complete_command_args(editor, SHELL_SIGNATURE, &SHELL_COMPLETER, input, 0)
    };
    let callback = move |cx: &mut compositor::Context, input: &str, event: PromptEvent| {
        if event != PromptEvent::Validate || input.is_empty() {
            return;
        }
        match Args::parse(input, SHELL_SIGNATURE, true, |token| {
            expansion::expand(cx.editor, token).map_err(|err| err.into())
        }) {
            Ok(args) => callback_fn(cx, args),
            Err(err) => cx.editor.set_error(err.to_string()),
        }
    };

    match cmdline_style {
        CmdlineStyle::Popup => {
            let cmdline =
                ui::CmdlinePopup::new(prompt, Some('|'), completer, callback, CmdlineStyle::Popup);
            cx.push_layer(Box::new(cmdline));
        }
        CmdlineStyle::Bottom => {
            let mut prompt = Prompt::new(prompt, Some('|'), completer, callback);
            prompt.recalculate_completion(cx.editor);
            cx.push_layer(Box::new(prompt));
        }
    }
}

fn shell_prompt_for_behavior(cx: &mut Context, prompt: Cow<'static, str>, behavior: ShellBehavior) {
    shell_prompt(cx, prompt, move |cx, args| {
        shell(cx, args.join(" ").as_str(), &behavior)
    })
}

fn suspend(_cx: &mut Context) {
    #[cfg(not(windows))]
    {
        // SAFETY: These are calls to standard POSIX functions.
        // Unsafe is necessary since we are calling outside of Rust.
        let is_session_leader = unsafe { libc::getpid() == libc::getsid(0) };

        // If helix is the session leader, there is nothing to suspend to, so skip
        if is_session_leader {
            return;
        }
        _cx.block_try_flush_writes().ok();
        signal_hook::low_level::raise(signal_hook::consts::signal::SIGTSTP).unwrap();
    }
}

fn add_newline_above(cx: &mut Context) {
    add_newline_impl(cx, Open::Above);
}

fn add_newline_below(cx: &mut Context) {
    add_newline_impl(cx, Open::Below)
}

fn add_newline_impl(cx: &mut Context, open: Open) {
    let count = cx.count();
    let (view, doc) = current!(cx.editor);
    let selection = doc.selection(view.id);
    let text = doc.text();
    let slice = text.slice(..);

    let changes = selection.into_iter().map(|range| {
        let (start, end) = range.line_range(slice);
        let line = match open {
            Open::Above => start,
            Open::Below => end + 1,
        };
        let pos = text.line_to_char(line);
        (
            pos,
            pos,
            Some(doc.line_ending.as_str().repeat(count).into()),
        )
    });

    let transaction = Transaction::change(text, changes);
    doc.apply(&transaction, view.id);
}

#[derive(Debug, PartialEq, Eq)]
pub enum MoveSelection {
    Below,
    Above,
}

/// Move line or block of text in specified direction.
/// The function respects single line, single selection, multiple lines using
/// several cursors and multiple selections.
///
/// The lines of all selections are merged into sorted blocks of lines (overlapping or adjacent
/// line ranges become one block, since they move together). Each block swaps places with the
/// line above or below it; a block already at the edge of the document stays where it is
/// without stopping the other blocks. The swap keeps the length of the text, so each block's
/// change is independent and the changes never overlap.
fn move_selection(cx: &mut Context, direction: MoveSelection) {
    let (view, doc) = current!(cx.editor);
    let selection = doc.selection(view.id).clone();
    // A cheap snapshot: the old positions are still needed after the change is applied.
    let text = doc.text().clone();
    let slice = text.slice(..);
    let len_lines = slice.len_lines();
    // A text ending in a line ending has an empty last "line" after it, which is not a line
    // to swap with.
    let last_line = if len_lines > 1 && slice.line(len_lines - 1).len_chars() == 0 {
        len_lines - 2
    } else {
        len_lines - 1
    };

    // Blocks of lines (first, last, index of the block's first range) in document order.
    let mut line_ranges: Vec<(usize, usize, usize)> = selection
        .iter()
        .enumerate()
        .map(|(i, range)| {
            let (start, end) = range.line_range(slice);
            (start, end, i)
        })
        .collect();
    line_ranges.sort_unstable();
    let mut blocks: Vec<(usize, usize)> = Vec::new();
    for &(start, end, _) in &line_ranges {
        match blocks.last_mut() {
            Some((_, last_end)) if start <= *last_end + 1 => *last_end = (*last_end).max(end),
            _ => blocks.push((start, end)),
        }
    }

    let mut changes = Vec::new();
    // (first line, last line, chars the block's text moves by) of the blocks that move.
    let mut moved: Vec<(usize, usize, isize)> = Vec::new();
    for (start, end) in blocks {
        let block_start = slice.line_to_char(start);
        let block_end = line_end_char_index(&slice, end);
        match direction {
            MoveSelection::Above => {
                if start == 0 {
                    continue;
                }
                let prev_start = slice.line_to_char(start - 1);
                let prev_end = line_end_char_index(&slice, start - 1);
                let mut new_text = String::from(slice.slice(block_start..block_end));
                new_text.extend(slice.slice(prev_end..block_start).chunks());
                new_text.extend(slice.slice(prev_start..prev_end).chunks());
                changes.push((prev_start, block_end, Some(Tendril::from(new_text))));
                moved.push((start, end, -((block_start - prev_start) as isize)));
            }
            MoveSelection::Below => {
                if end >= last_line {
                    continue;
                }
                let next_start = slice.line_to_char(end + 1);
                let next_end = line_end_char_index(&slice, end + 1);
                let mut new_text = String::from(slice.slice(next_start..next_end));
                new_text.extend(slice.slice(block_end..next_start).chunks());
                new_text.extend(slice.slice(block_start..block_end).chunks());
                changes.push((block_start, next_end, Some(Tendril::from(new_text))));
                moved.push((start, end, (next_end - block_end) as isize));
            }
        }
    }
    if changes.is_empty() {
        return;
    }

    let transaction = Transaction::change(&text, changes.into_iter());
    doc.apply(&transaction, view.id);
    let len_chars = doc.text().len_chars();

    // The selections move with the text of their block.
    let ranges: SmallVec<[Range; 1]> = selection
        .iter()
        .map(|range| {
            let (start, _) = range.line_range(slice);
            let shift = moved
                .iter()
                .find(|&&(first, last, _)| (first..=last).contains(&start))
                .map_or(0, |&(_, _, shift)| shift);
            let shift_pos = |pos: usize| (pos.saturating_add_signed(shift)).min(len_chars);
            Range::new(shift_pos(range.anchor), shift_pos(range.head))
        })
        .collect();
    doc.set_selection(view.id, Selection::new(ranges, selection.primary_index()));
}

fn move_lines_up(cx: &mut Context) {
    move_selection(cx, MoveSelection::Above)
}

fn move_lines_down(cx: &mut Context) {
    move_selection(cx, MoveSelection::Below)
}

enum IncrementDirection {
    Increase,
    Decrease,
}

/// Increment objects within selections by count.
fn increment(cx: &mut Context) {
    increment_impl(cx, IncrementDirection::Increase);
}

/// Decrement objects within selections by count.
fn decrement(cx: &mut Context) {
    increment_impl(cx, IncrementDirection::Decrease);
}

/// Increment objects within selections by `amount`.
/// A negative `amount` will decrement objects within selections.
fn increment_impl(cx: &mut Context, increment_direction: IncrementDirection) {
    let sign = match increment_direction {
        IncrementDirection::Increase => 1,
        IncrementDirection::Decrease => -1,
    };
    let mut amount = sign * cx.count() as i64;
    // If the register is `#` then increase or decrease the `amount` by 1 per element
    let increase_by = if cx.register == Some('#') { sign } else { 0 };

    let (view, doc) = current!(cx.editor);
    let selection = doc.selection(view.id);
    let text = doc.text().slice(..);

    let mut new_selection_ranges = SmallVec::new();
    let mut cumulative_length_diff: i128 = 0;
    let mut changes = vec![];

    for range in selection {
        let selected_text: Cow<str> = range.fragment(text);
        let new_from = ((range.from() as i128) + cumulative_length_diff) as usize;
        let incremented = [increment::integer, increment::date_time]
            .iter()
            .find_map(|incrementor| incrementor(selected_text.as_ref(), amount));

        amount += increase_by;

        match incremented {
            None => {
                let new_range = Range::new(
                    new_from,
                    (range.to() as i128 + cumulative_length_diff) as usize,
                );
                new_selection_ranges.push(new_range);
            }
            Some(new_text) => {
                let new_range = Range::new(new_from, new_from + new_text.len());
                cumulative_length_diff += new_text.len() as i128 - selected_text.len() as i128;
                new_selection_ranges.push(new_range);
                changes.push((range.from(), range.to(), Some(new_text.into())));
            }
        }
    }

    if !changes.is_empty() {
        let new_selection = Selection::new(new_selection_ranges, selection.primary_index());
        let transaction = Transaction::change(doc.text(), changes.into_iter());
        let transaction = transaction.with_selection(new_selection);
        doc.apply(&transaction, view.id);
        exit_select_mode(cx);
    }
}

fn goto_next_tabstop(cx: &mut Context) {
    goto_next_tabstop_impl(cx, Direction::Forward)
}

fn goto_prev_tabstop(cx: &mut Context) {
    goto_next_tabstop_impl(cx, Direction::Backward)
}

fn goto_next_tabstop_impl(cx: &mut Context, direction: Direction) {
    let (view, doc) = current!(cx.editor);
    let view_id = view.id;
    let Some(mut snippet) = doc.active_snippet.take() else {
        cx.editor.set_error("no snippet is currently active");
        return;
    };
    let tabstop = match direction {
        Direction::Forward => Some(snippet.next_tabstop(doc.selection(view_id))),
        Direction::Backward => snippet
            .prev_tabstop(doc.selection(view_id))
            .map(|selection| (selection, false)),
    };
    let Some((selection, last_tabstop)) = tabstop else {
        return;
    };
    doc.set_selection(view_id, selection);
    if !last_tabstop {
        doc.active_snippet = Some(snippet)
    }
    if cx.editor.mode() == Mode::Insert {
        cx.on_next_key_fallback(|cx, key| {
            if let Some(c) = key.unmodified_char() {
                let (view, doc) = current!(cx.editor);
                if let Some(snippet) = &doc.active_snippet {
                    doc.apply(&snippet.delete_placeholder(doc.text()), view.id);
                }
                insert_char(cx, c);
            }
        })
    }
}

fn record_macro(cx: &mut Context) {
    if let Some((reg, mut keys)) = cx.editor.macro_recording.take() {
        // Remove the keypress which ends the recording
        keys.pop();
        let s = keys
            .into_iter()
            .map(|key| {
                let s = key.to_string();
                if s.chars().count() == 1 {
                    s
                } else {
                    format!("<{}>", s)
                }
            })
            .collect::<String>();
        match cx.editor.registers.write(reg, vec![s]) {
            Ok(_) => cx
                .editor
                .set_status(format!("Recorded to register [{}]", reg)),
            Err(err) => cx.editor.set_error(err.to_string()),
        }
    } else {
        let reg = cx.register.take().unwrap_or('@');
        cx.editor.macro_recording = Some((reg, Vec::new()));
        cx.editor
            .set_status(format!("Recording to register [{}]", reg));
    }
}

fn replay_macro(cx: &mut Context) {
    let reg = cx.register.unwrap_or('@');

    if cx.editor.macro_replaying.contains(&reg) {
        cx.editor.set_error(format!(
            "Cannot replay from register [{}] because already replaying from same register",
            reg
        ));
        return;
    }

    let keys: Vec<KeyEvent> = if let Some(keys) = cx
        .editor
        .registers
        .read(reg, cx.editor)
        .filter(|values| values.len() == 1)
        .map(|mut values| values.next().unwrap())
    {
        match helix_view::input::parse_macro(&keys) {
            Ok(keys) => keys,
            Err(err) => {
                cx.editor.set_error(format!("Invalid macro: {}", err));
                return;
            }
        }
    } else {
        cx.editor.set_error(format!("Register [{}] empty", reg));
        return;
    };

    // Once the macro has been fully validated, it's marked as being under replay
    // to ensure we don't fall into infinite recursion.
    cx.editor.macro_replaying.push(reg);

    let count = cx.count();
    cx.callback.push(Box::new(move |compositor, cx| {
        for _ in 0..count {
            for &key in keys.iter() {
                compositor.handle_event(&compositor::Event::Key(key), cx);
            }
        }
        // The macro under replay is cleared at the end of the callback, not in the
        // macro replay context, or it will not correctly protect the user from
        // replaying recursively.
        cx.editor.macro_replaying.pop();
    }));
}

fn goto_word(cx: &mut Context) {
    jump_to_word(cx, Movement::Move)
}

fn extend_to_word(cx: &mut Context) {
    jump_to_word(cx, Movement::Extend)
}

fn jump_to_label(cx: &mut Context, mut labels: Vec<Range>, behaviour: Movement) {
    let doc = doc!(cx.editor);
    let alphabet = &cx.editor.config().jump_label_alphabet;
    // An empty alphabet (`jump-label-alphabet = ""`) has no labels to show.
    if labels.is_empty() || alphabet.is_empty() {
        return;
    }
    // Two-char labels can only tell apart `alphabet.len()²` candidates.
    labels.truncate(alphabet.len().saturating_mul(alphabet.len()));
    let alphabet_char = |i| {
        let mut res = Tendril::new();
        res.push(alphabet[i]);
        res
    };

    // Add label for each jump candidate to the View as virtual text.
    let text = doc.text().slice(..);
    let mut overlays: Vec<_> = labels
        .iter()
        .enumerate()
        .flat_map(|(i, range)| {
            // Prefer "lower" chars of the given alphabeth.
            // Use all possible combinations of lower chars before extending
            // the used subset upwards.
            // E.g., "abc..." will lead to label sequence
            // "aa", "ba", "ab", "bb", "ca", "cb", "ac", "bc", "cc", ...
            // Labels are generated in a square manner as illustrated by the
            // schematic below.
            //    a  b  c  d
            // a  0  1  4  9
            // b  2  3  5 10
            // c  6  7  8 11
            // d 12 13 14 15
            // The column index determines the leading (outer) char,
            // the row index determines the trailing (inner) char.
            let base = (i as f64).sqrt() as usize;
            let offset = i - base * base;

            let outer = if offset < base { base } else { offset - base };
            let inner = if offset < base { offset } else { base };
            [
                Overlay::new(range.from(), alphabet_char(outer)),
                Overlay::new(
                    graphemes::next_grapheme_boundary(text, range.from()),
                    alphabet_char(inner),
                ),
            ]
        })
        .collect();
    overlays.sort_unstable_by_key(|overlay| overlay.char_idx);
    let (view, doc) = current!(cx.editor);
    doc.set_jump_labels(view.id, overlays);

    // Accept two characters matching a visible label. Jump to the candidate
    // for that label if it exists.
    let primary_selection = doc.selection(view.id).primary();
    let view_id = view.id;
    let doc = doc.id();
    cx.on_next_key(move |cx, event| {
        let alphabet = &cx.editor.config().jump_label_alphabet;
        let Some(outer) = event
            .char()
            .filter(|_| event.modifiers.is_empty())
            .and_then(|ch| alphabet.iter().position(|&it| it == ch))
        else {
            doc_mut!(cx.editor, &doc).remove_jump_labels(view_id);
            return;
        };

        cx.on_next_key(move |cx, event| {
            doc_mut!(cx.editor, &doc).remove_jump_labels(view_id);
            let alphabet = &cx.editor.config().jump_label_alphabet;
            let Some(inner) = event
                .char()
                .filter(|_| event.modifiers.is_empty())
                .and_then(|ch| alphabet.iter().position(|&it| it == ch))
            else {
                return;
            };
            // Mapping back a label to an index requires to distinguish 2 cases
            // (see label generation above for illustration):
            // 1. We are in the new column
            //    => size of inner square + pos in column.
            // 2. We are in the new row (including corner)
            //    => size of extended inner square + pos in row.
            let index = if outer > inner {
                outer * outer + inner
            } else {
                inner * (inner + 1) + outer
            };
            if let Some(mut range) = labels.get(index).copied() {
                range = if behaviour == Movement::Extend {
                    let anchor = if range.anchor < range.head {
                        let from = primary_selection.from();
                        if range.anchor < from {
                            range.anchor
                        } else {
                            from
                        }
                    } else {
                        let to = primary_selection.to();
                        if range.anchor > to {
                            range.anchor
                        } else {
                            to
                        }
                    };
                    Range::new(anchor, range.head)
                } else {
                    range.with_direction(Direction::Forward)
                };
                let doc = doc_mut!(cx.editor, &doc);
                let view = view_mut!(cx.editor, view_id);
                push_jump(view, doc);
                doc.set_selection(view_id, range.into());
            }
        });
    });
}

fn jump_to_word(cx: &mut Context, behaviour: Movement) {
    // Calculate the jump candidates: ranges for any visible words with two or
    // more characters.
    let alphabet = &cx.editor.config().jump_label_alphabet;
    if alphabet.is_empty() {
        return;
    }
    let jump_label_limit = alphabet.len() * alphabet.len();
    let mut words = Vec::with_capacity(jump_label_limit);
    let (view, doc) = current_ref!(cx.editor);
    let text = doc.text().slice(..);
    let annotations = view.text_annotations(doc, None);

    // This is not necessarily exact if there is virtual text like soft wrap.
    // It's ok though because the extra jump labels will not be rendered.
    let start = text.line_to_char(text.char_to_line(doc.view_offset(view.id).anchor));
    let end = text.line_to_char(view.estimate_last_doc_line(&annotations, doc) + 1);

    let primary_selection = doc.selection(view.id).primary();
    let cursor = primary_selection.cursor(text);
    let mut cursor_fwd = Range::point(cursor);
    let mut cursor_rev = Range::point(cursor);
    if text.get_char(cursor).is_some_and(|c| !c.is_whitespace()) {
        let cursor_word_end = movement::move_next_word_end(text, &annotations, cursor_fwd, 1);
        //  single grapheme words need a special case
        if cursor_word_end.anchor == cursor {
            cursor_fwd = cursor_word_end;
        }
        let cursor_word_start = movement::move_prev_word_start(text, &annotations, cursor_rev, 1);
        if cursor_word_start.anchor == next_grapheme_boundary(text, cursor) {
            cursor_rev = cursor_word_start;
        }
    }
    'outer: loop {
        let mut changed = false;
        while cursor_fwd.head < end {
            cursor_fwd = movement::move_next_word_end(text, &annotations, cursor_fwd, 1);
            // The cursor is on a word that is atleast two graphemes long and
            // madeup of word characters. The latter condition is needed because
            // move_next_word_end simply treats a sequence of characters from
            // the same char class as a word so `=<` would also count as a word.
            let add_label = text
                .slice(..cursor_fwd.head)
                .graphemes_rev()
                .take(2)
                .take_while(|g| g.chars().all(char_is_word))
                .count()
                == 2;
            if !add_label {
                continue;
            }
            changed = true;
            // skip any leading whitespace
            cursor_fwd.anchor += text
                .chars_at(cursor_fwd.anchor)
                .take_while(|&c| !char_is_word(c))
                .count();
            words.push(cursor_fwd);
            if words.len() == jump_label_limit {
                break 'outer;
            }
            break;
        }
        while cursor_rev.head > start {
            cursor_rev = movement::move_prev_word_start(text, &annotations, cursor_rev, 1);
            // The cursor is on a word that is atleast two graphemes long and
            // madeup of word characters. The latter condition is needed because
            // move_prev_word_start simply treats a sequence of characters from
            // the same char class as a word so `=<` would also count as a word.
            let add_label = text
                .slice(cursor_rev.head..)
                .graphemes()
                .take(2)
                .take_while(|g| g.chars().all(char_is_word))
                .count()
                == 2;
            if !add_label {
                continue;
            }
            changed = true;
            cursor_rev.anchor -= text
                .chars_at(cursor_rev.anchor)
                .reversed()
                .take_while(|&c| !char_is_word(c))
                .count();
            words.push(cursor_rev);
            if words.len() == jump_label_limit {
                break 'outer;
            }
            break;
        }
        if !changed {
            break;
        }
    }
    drop(annotations);
    jump_to_label(cx, words, behaviour)
}

fn lsp_or_syntax_symbol_picker(cx: &mut Context) {
    let doc = doc!(cx.editor);

    if doc
        .language_servers_with_feature(LanguageServerFeature::DocumentSymbols)
        .next()
        .is_some()
    {
        lsp::symbol_picker(cx);
    } else if doc.syntax().is_some() {
        syntax_symbol_picker(cx);
    } else {
        cx.editor
            .set_error("No language server supporting document symbols or syntax info available");
    }
}

fn lsp_or_syntax_workspace_symbol_picker(cx: &mut Context) {
    let doc = doc!(cx.editor);

    if doc
        .language_servers_with_feature(LanguageServerFeature::WorkspaceSymbols)
        .next()
        .is_some()
    {
        lsp::workspace_symbol_picker(cx);
    } else {
        syntax_workspace_symbol_picker(cx);
    }
}

fn fold(cx: &mut Context) {
    let command: MappableCommand = ":fold --all --auto".parse().unwrap();
    command.execute(cx);
}

/// Opens the folds at the cursors' lines (anywhere on the line a fold hangs from); without
/// one there, the folds the selections overlap (`:unfold --auto`).
fn unfold(cx: &mut Context) {
    unfold_at_cursors(cx, false)
}

/// Like [`unfold`], the folds inside them too (`z O`).
fn unfold_recursive(cx: &mut Context) {
    unfold_at_cursors(cx, true)
}

fn unfold_at_cursors(cx: &mut Context, recursive: bool) {
    let (view, doc) = current!(cx.editor);
    let lines = cursor_lines(doc, view);
    let folds = folds_at_lines(doc, view, &lines, recursive);
    if !folds.is_empty() {
        doc.remove_folds(view, folds);
        return;
    }
    let line = if recursive {
        ":unfold --auto --recursive"
    } else {
        ":unfold --auto"
    };
    let command: MappableCommand = line.parse().unwrap();
    command.execute(cx);
}

fn fold_all(cx: &mut Context) {
    let command: MappableCommand = ":fold --all --document --auto".parse().unwrap();
    command.execute(cx);
}

fn unfold_all(cx: &mut Context) {
    let command: MappableCommand = ":unfold --auto --document --recursive".parse().unwrap();
    command.execute(cx);
}

fn fold_indent(cx: &mut Context) {
    let command: MappableCommand = ":fold --indent".parse().unwrap();
    command.execute(cx);
}

/// Opens the folds at the cursors' lines, or folds there (`z a`, `z Alt-f`): like Vim's `za`.
fn toggle_fold(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let lines = cursor_lines(doc, view);
    let folds = folds_at_lines(doc, view, &lines, false);
    if !folds.is_empty() {
        doc.remove_folds(view, folds);
        return;
    }
    // a text object there, else the block of more indented lines
    let loader = cx.editor.syn_loader.load();
    let has_textobjects = doc
        .syntax()
        .is_some_and(|syntax| loader.textobject_query(syntax.root_language()).is_some());
    drop(loader);
    if has_textobjects {
        toggle_textobject_fold(cx);
    } else {
        fold_indent(cx);
    }
}

/// Folds the text object at the primary cursor, or opens its fold (what `z Alt-f` did).
fn toggle_textobject_fold(cx: &mut Context) {
    use graphemes::ensure_grapheme_boundary_prev;
    use text_folding::{Fold, FoldObject};

    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let cursor = doc.selection(view.id).primary().cursor(text);
    let loader = cx.editor.syn_loader.load();

    let Some(syntax) = doc.syntax() else {
        cx.editor
            .set_error("Syntax is unavailable in the current buffer.");
        return;
    };

    let Some(textobject_query) = loader.textobject_query(syntax.root_language()) else {
        cx.editor.set_error("Failed to compile text object query.");
        return;
    };

    let textobjects = &["class.around", "function.around", "comment.around"];
    let root_node = syntax.tree().root_node();

    // search for a textobject at the cursor
    let Some((capture_name, node_range)) = textobject_query
        .capture_nodes_all(textobjects, &root_node, text)
        .map(|(cap, node)| (cap.name(textobject_query.query()), node.byte_range()))
        .filter(|(_, range)| range.contains(&text.char_to_byte(cursor)))
        .min_by_key(|(_, range)| range.len())
        .map(|(cap, range)| {
            (cap, {
                let start = text.byte_to_char(range.start);
                let end = ensure_grapheme_boundary_prev(text, text.byte_to_char(range.end - 1));
                start..=end
            })
        })
    else {
        // none there (a Go import block, say): what `z f` falls back to, the language
        // server's folding range or the block of more indented lines
        let command: MappableCommand = ":fold --all --auto".parse().unwrap();
        command.execute(cx);
        return;
    };

    let object = {
        let textobject = match capture_name {
            "class.around" => "class",
            "function.around" => "function",
            "comment.around" => "comment",
            other => unreachable!("Unexpected textobject {other}"),
        };
        FoldObject::TextObject(textobject)
    };

    let fold = doc.fold_container(view.id).and_then(|container| {
        container.find(&object, &node_range, |fold| fold.header()..=fold.end.target)
    });
    if let Some(fold) = fold {
        doc.remove_folds(view, vec![fold.start_idx()]);
        return;
    }

    let header = *node_range.start();
    let target = {
        match capture_name {
            "class.around" | "function.around" => {
                let capture = match capture_name {
                    "class.around" => "class.inside",
                    "function.around" => "function.inside",
                    _ => unreachable!(),
                };
                let byte_range = {
                    let start = text.char_to_byte(*node_range.start());
                    let end = text.char_to_byte(next_grapheme_boundary(text, *node_range.end()));
                    start..end
                };
                let node = syntax
                    .descendant_for_byte_range(byte_range.start as u32, byte_range.end as u32)
                    .expect("The range must belong to the captured node.");
                let Some(target) = || -> Option<_> {
                    textobject_query
                        .capture_nodes(capture, &node, text)?
                        .next()
                        .map(|cap_node| {
                            let start = text.byte_to_char(cap_node.start_byte());
                            let end = ensure_grapheme_boundary_prev(
                                text,
                                text.byte_to_char(cap_node.end_byte() - 1),
                            );
                            start..=end
                        })
                }() else {
                    return;
                };
                target
            }
            "comment.around" => {
                let start_line = text.char_to_line(*node_range.start());
                let end_line = text.char_to_line(*node_range.end());
                if start_line >= end_line {
                    cx.editor.set_status("One-line comment does not fold.");
                    return;
                }
                let start = text.line_to_char(start_line + 1)
                    + text
                        .line(start_line + 1)
                        .first_non_whitespace_char()
                        .unwrap_or(0);
                start..=*node_range.end()
            }
            other => unreachable!("Unexpected textobject {other}"),
        }
    };

    let new_fold = Fold::new_points(text, object, header, &target);
    doc.add_folds(view, vec![new_fold]);
}

/// The lines of the cursors of `view`.
fn cursor_lines(doc: &Document, view: &View) -> Vec<usize> {
    let text = doc.text().slice(..);
    doc.selection(view.id)
        .iter()
        .map(|range| range.cursor_line(text))
        .collect()
}

/// The folds of `view` at `lines`: those hanging from one of them (the line before the first
/// they hide) or holding one; the outermost ones, unless `recursive` (then the ones inside
/// them too). As start indices, for [`Document::remove_folds`].
pub(crate) fn folds_at_lines(
    doc: &Document,
    view: &View,
    lines: &[usize],
    recursive: bool,
) -> Vec<usize> {
    let Some(container) = doc.fold_container(view.id) else {
        return Vec::new();
    };
    let points = container.start_points();
    // the outermost folds at the lines
    let outer: Vec<(usize, usize)> = points
        .iter()
        .filter(|start| start.is_superest())
        .map(|start| {
            let fold = start.fold(container);
            (fold.start.line.saturating_sub(1), fold.end.line)
        })
        .filter(|(header, last)| lines.iter().any(|line| header <= line && line <= last))
        .collect();
    points
        .iter()
        .enumerate()
        .filter(|(_, start)| start.is_superest() || recursive)
        .filter(|(_, start)| {
            let fold = start.fold(container);
            let (header, last) = (fold.start.line.saturating_sub(1), fold.end.line);
            outer
                .iter()
                .any(|(outer_header, outer_last)| *outer_header <= header && last <= *outer_last)
        })
        .map(|(index, _)| index)
        .collect()
}

/// Opens the folds at `line` of `view`, or folds the block of more indented lines starting
/// there (a click in the fold column). Whether something changed.
pub(crate) fn toggle_fold_at_line(editor: &mut Editor, view_id: ViewId, line: usize) -> bool {
    use text_folding::{line_fold_points, FoldObject};
    if !editor.tree.contains(view_id) {
        return false;
    }
    let view = editor.tree.get(view_id);
    let Some(doc) = editor.documents.get_mut(&view.doc) else {
        return false;
    };
    let folds = folds_at_lines(doc, view, &[line], false);
    if !folds.is_empty() {
        doc.remove_folds(view, folds);
        return true;
    }
    let text = doc.text().slice(..);
    let tab_width = doc.tab_width();
    if !helix_view::gutter::starts_block(text, line, tab_width) {
        return false;
    }
    // the block: the lines after `line` more indented than it (blank ones in between)
    let indent = |line: usize| -> Option<usize> {
        let mut width = 0;
        for ch in text.line(line).chars() {
            match ch {
                ' ' => width += 1,
                '\t' => width += tab_width.max(1) - width % tab_width.max(1),
                '\n' | '\r' => return None,
                _ => return Some(width),
            }
        }
        None
    };
    let Some(own) = indent(line) else {
        return false;
    };
    let mut last = line;
    for next in line + 1..text.len_lines() {
        match indent(next) {
            Some(width) if width > own => last = next,
            Some(_) => break,
            None => {}
        }
    }
    let Some(points) = line_fold_points(text, FoldObject::Indent, line, last) else {
        return false;
    };
    doc.replace_folds(view, vec![points]);
    true
}

#[cfg(test)]
mod global_replace_tests {
    use super::{replace_in_line, replace_in_line_bytes, replace_target_is_fresh};
    use helix_view::DocumentId;

    #[test]
    fn replaces_in_lines_that_are_not_utf8() {
        let m = matcher("caf", false);
        // "café au lait" in Latin-1: é is the single byte 0xE9
        let line = b"caf\xe9 au lait";
        assert_eq!(
            replace_in_line_bytes(&m, line, "th"),
            Some((b"th\xe9 au lait".to_vec(), 1))
        );
        // the bytes around a match are kept as they are
        let m = matcher("lait", false);
        assert_eq!(
            replace_in_line_bytes(&m, line, "milk"),
            Some((b"caf\xe9 au milk".to_vec(), 1))
        );
    }

    #[test]
    fn line_numbers_of_a_changed_buffer_are_not_trusted() {
        let id = DocumentId::default();
        // searched in the buffer, which hasn't changed since
        assert!(replace_target_is_fresh(
            Some((id, 3, true)),
            Some(Some((id, 3)))
        ));
        // the buffer was edited after the search
        assert!(!replace_target_is_fresh(
            Some((id, 4, true)),
            Some(Some((id, 3)))
        ));
        // searched on disk, the buffer (opened since) holds what is on disk
        assert!(replace_target_is_fresh(Some((id, 1, false)), Some(None)));
        // searched on disk, but the buffer has unsaved edits
        assert!(!replace_target_is_fresh(Some((id, 2, true)), Some(None)));
        // a file that isn't open, searched on disk
        assert!(replace_target_is_fresh(None, Some(None)));
        // searched in a buffer that has been closed since
        assert!(!replace_target_is_fresh(None, Some(Some((id, 3)))));
        // results of two searches
        assert!(!replace_target_is_fresh(None, None));
    }
    use grep_regex::RegexMatcherBuilder;

    fn matcher(query: &str, smart_case: bool) -> grep_regex::RegexMatcher {
        RegexMatcherBuilder::new()
            .case_smart(smart_case)
            .build(query)
            .unwrap()
    }

    #[test]
    fn replaces_every_match_in_the_line() {
        let m = matcher("foo", false);
        assert_eq!(
            replace_in_line(&m, "foo bar foo", "baz"),
            Some(("baz bar baz".to_string(), 2))
        );
    }

    #[test]
    fn expands_numbered_and_named_captures() {
        let m = matcher(r"(?P<first>\w+)-(\w+)", false);
        assert_eq!(
            replace_in_line(&m, "ab-cd", "$2-${first}"),
            Some(("cd-ab".to_string(), 1))
        );
    }

    #[test]
    fn dollar_dollar_is_a_literal_dollar_and_empty_deletes() {
        let m = matcher("price", false);
        assert_eq!(
            replace_in_line(&m, "price", "$$5"),
            Some(("$5".to_string(), 1))
        );
        assert_eq!(
            replace_in_line(&m, "a price b", ""),
            Some(("a  b".to_string(), 1))
        );
    }

    #[test]
    fn smart_case_follows_the_query() {
        let insensitive = matcher("foo", true);
        assert_eq!(
            replace_in_line(&insensitive, "Foo", "x"),
            Some(("x".to_string(), 1))
        );
        let sensitive = matcher("Foo", true);
        assert_eq!(replace_in_line(&sensitive, "foo", "x"), None);
    }

    #[test]
    fn no_match_is_none() {
        let m = matcher("zzz", false);
        assert_eq!(replace_in_line(&m, "foo", "x"), None);
    }
}

#[cfg(test)]
mod global_search_selection_tests {
    use super::selection_for_global_search_match;
    use helix_core::Rope;

    #[test]
    fn selects_the_match_not_the_line() {
        let text = Rope::from("hello search term world\n");
        let line = text.line(0).to_string();
        let start = super::chars_before(&line, line.find("search").unwrap());
        let end = super::chars_before(&line, line.find(" term").unwrap());

        let selection = selection_for_global_search_match(text.slice(..), 0, start, end).unwrap();
        assert_eq!(selection.primary().fragment(text.slice(..)), "search");
    }

    #[test]
    fn counts_chars_not_bytes() {
        let text = Rope::from("日本語 match\nsecond\n");
        let line = "日本語 match";
        let start = super::chars_before(line, line.find("match").unwrap());
        assert_eq!(start, 4);
        let selection =
            selection_for_global_search_match(text.slice(..), 0, start, start + "match".len())
                .unwrap();
        assert_eq!(selection.primary().fragment(text.slice(..)), "match");
        let selection =
            selection_for_global_search_match(text.slice(..), 1, 0, "second".len()).unwrap();
        assert_eq!(selection.primary().fragment(text.slice(..)), "second");
    }

    #[test]
    fn a_match_that_is_gone_is_not_a_selection() {
        let text = Rope::from("short\n");
        assert!(selection_for_global_search_match(text.slice(..), 5, 0, 1).is_none());
        assert!(selection_for_global_search_match(text.slice(..), 0, 0, 99).is_none());
        assert!(selection_for_global_search_match(text.slice(..), 0, 3, 1).is_none());
    }
}

#[cfg(test)]
mod select_all_textobject_tests {
    use super::{select_all_paragraph_textobject_ranges, select_all_word_textobject_ranges};
    use helix_core::{textobject::TextObject, Range, Rope};

    fn fragments(text: &Rope, ranges: &[Range]) -> Vec<String> {
        ranges
            .iter()
            .map(|range| range.fragment(text.slice(..)).into_owned())
            .collect()
    }

    #[test]
    fn every_word_once() {
        let text = Rope::from("foo bar.baz qux");
        let all = Range::new(0, text.len_chars());
        let words =
            select_all_word_textobject_ranges(text.slice(..), all, TextObject::Inside, false);
        assert_eq!(fragments(&text, &words), ["foo", "bar", ".", "baz", "qux"]);
    }

    /// A WORD found from the whitespace after it ends where the search is: it must not be
    /// taken again (which never moved on).
    #[test]
    fn every_long_word_once() {
        let text = Rope::from("foo bar.baz  qux\n");
        let all = Range::new(0, text.len_chars());
        let inside =
            select_all_word_textobject_ranges(text.slice(..), all, TextObject::Inside, true);
        assert_eq!(fragments(&text, &inside), ["foo", "bar.baz", "qux"]);
        let around =
            select_all_word_textobject_ranges(text.slice(..), all, TextObject::Around, true);
        // the last one takes the whitespace on its left, there is none on its right
        assert_eq!(fragments(&text, &around), ["foo ", "bar.baz  ", "  qux"]);
    }

    #[test]
    fn every_paragraph_once() {
        let text = Rope::from("a\nb\n\nc\n\n\nd\n");
        let all = Range::new(0, text.len_chars());
        let inside =
            select_all_paragraph_textobject_ranges(text.slice(..), all, TextObject::Inside);
        assert_eq!(fragments(&text, &inside), ["a\nb\n", "c\n", "d\n"]);
    }
}

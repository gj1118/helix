use anyhow::{anyhow, bail, Error};
use arc_swap::access::DynAccess;
use arc_swap::ArcSwap;
use futures_util::future::BoxFuture;
use futures_util::FutureExt;
use helix_core::auto_pairs::AutoPairs;
use helix_core::chars::char_is_word;
use helix_core::command_line::Token;
use helix_core::diagnostic::DiagnosticProvider;
use helix_core::doc_formatter::TextFormat;
use helix_core::encoding::Encoding;
use helix_core::snippets::{ActiveSnippet, SnippetRenderCtx};
use helix_core::syntax::config::LanguageServerFeature;
use helix_core::text_annotations::{InlineAnnotation, Overlay};
use helix_core::text_folding::{EndFoldPoint, FoldContainer, StartFoldPoint};
use helix_event::TaskController;
use helix_lsp::lsp::DocumentSymbol;
use helix_lsp::util::lsp_pos_to_pos;
use helix_stdx::faccess::{copy_metadata, readonly};
use helix_vcs::{DiffHandle, DiffProviderRegistry};
use std::sync::OnceLock;
use thiserror;

use ::parking_lot::Mutex;
use serde::de::{self, Deserialize, Deserializer};
use serde::Serialize;
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Weak};
use std::time::SystemTime;

use helix_core::{
    editor_config::EditorConfig,
    encoding,
    history::{History, State, UndoKind},
    indent::{auto_detect_indent_style, IndentStyle},
    line_ending::auto_detect_line_ending,
    syntax::{self, config::LanguageConfiguration},
    ChangeSet, Diagnostic, LineEnding, Range, Rope, RopeBuilder, RopeSlice, Selection, Syntax,
    Transaction,
};

use crate::{
    editor::Config,
    events::{DocumentDidChange, SelectionDidChange},
    expansion,
    view::ViewPosition,
    DocumentId, Editor, Theme, View, ViewId,
};

/// 8kB of buffer space for encoding and decoding `Rope`s.
const BUF_SIZE: usize = 8192;

const DEFAULT_INDENT: IndentStyle = IndentStyle::Tabs;
const DEFAULT_TAB_WIDTH: usize = 4;

pub const DEFAULT_LANGUAGE_NAME: &str = "text";

pub const SCRATCH_BUFFER_NAME: &str = "[scratch]";

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum Mode {
    Normal = 0,
    Select = 1,
    Insert = 2,
}

impl Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Mode::Normal => f.write_str("normal"),
            Mode::Select => f.write_str("select"),
            Mode::Insert => f.write_str("insert"),
        }
    }
}

impl FromStr for Mode {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "normal" => Ok(Mode::Normal),
            "select" => Ok(Mode::Select),
            "insert" => Ok(Mode::Insert),
            _ => bail!("Invalid mode '{}'", s),
        }
    }
}

// toml deserializer doesn't seem to recognize string as enum
impl<'de> Deserialize<'de> for Mode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(de::Error::custom)
    }
}

impl Serialize for Mode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.collect_str(self)
    }
}
/// A snapshot of the text of a document that we want to write out to disk
#[derive(Debug, Clone)]
pub struct DocumentSavedEvent {
    pub revision: usize,
    pub save_time: SystemTime,
    pub doc_id: DocumentId,
    pub path: PathBuf,
    pub text: Rope,
}

pub type DocumentSavedEventResult = Result<DocumentSavedEvent, anyhow::Error>;

/// A sign a plugin put in the gutter (`buffer:set_signs`): drawn in the diagnostics column on
/// lines without a diagnostic.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginSign {
    pub plugin: String,
    /// The line (0-based).
    pub line: usize,
    /// One cell wide.
    pub text: String,
    /// A theme key, under `style`.
    pub scope: Option<String>,
    pub style: crate::graphics::Style,
}

/// A gutter column of a plugin (`buffer:set_gutter`): drawn before or after the configured
/// gutters of every window showing the buffer.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginGutter {
    pub plugin: String,
    /// The plugin's name for it (set again to change it).
    pub id: String,
    /// In cells, 1 at least.
    pub width: usize,
    /// Before the configured gutters (`false`: after them, next to the text).
    pub left: bool,
    /// Lower first among the columns of the same side.
    pub priority: i64,
    /// By line.
    pub cells: Vec<PluginGutterCell>,
}

/// What a plugin's gutter column shows on a line.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginGutterCell {
    /// The line (0-based).
    pub line: usize,
    /// At most the column's width.
    pub text: String,
    /// A theme key, under `style`.
    pub scope: Option<String>,
    pub style: crate::graphics::Style,
}

/// Text a plugin draws over the blank cells of a line (`buffer:set_overlays`): its
/// indentation, or after its end. The text of the line is never covered.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginOverlay {
    pub plugin: String,
    /// The line (0-based).
    pub line: usize,
    /// The column of its first cell, counted like the cursor's (tabs expanded).
    pub col: usize,
    pub text: String,
    /// The rows of a soft-wrapped line it is drawn on.
    pub rows: OverlayRows,
    /// A theme key, under `style`.
    pub scope: Option<String>,
    pub style: crate::graphics::Style,
}

/// The rows of a soft-wrapped line a [`PluginOverlay`] is drawn on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OverlayRows {
    /// The first row (the only one of a line that is not wrapped).
    #[default]
    First,
    /// The rows the line is wrapped onto, not the first.
    Wrapped,
    /// All of them.
    All,
}

impl OverlayRows {
    /// Whether it is drawn on the first row of a line (`first`), or on the others.
    pub fn on(self, first: bool) -> bool {
        match self {
            Self::First => first,
            Self::Wrapped => !first,
            Self::All => true,
        }
    }
}

/// A style a plugin gives the line numbers of some lines (`buffer:set_line_number_styles`).
#[derive(Debug, Clone, PartialEq)]
pub struct PluginLineNumberStyle {
    pub plugin: String,
    /// The lines (0-based, both included).
    pub first: usize,
    pub last: usize,
    /// A theme key, under `style`.
    pub scope: Option<String>,
    pub style: crate::graphics::Style,
}

/// A mark a plugin puts on the scrollbar (`buffer:set_scrollbar_marks`).
#[derive(Debug, Clone, PartialEq)]
pub struct PluginScrollbarMark {
    pub plugin: String,
    /// The line (0-based).
    pub line: usize,
    /// Its type: its text, priority and colour unless given here.
    pub kind: crate::scrollbar::MarkType,
    /// The level of its type's text (1 the first).
    pub level: usize,
    pub text: Option<String>,
    /// A theme key, under `style`.
    pub scope: Option<String>,
    pub style: Option<crate::graphics::Style>,
}

/// A range a plugin highlights with a theme key (`buffer:set_highlights`).
#[derive(Debug, Clone, PartialEq)]
pub struct PluginHighlight {
    pub plugin: String,
    /// Char indices.
    pub from: usize,
    pub to: usize,
    pub scope: String,
}

/// The context of the error of a failed save: which document, written to which path.
/// Displayed like the error itself, so the message shown is unchanged; take it out with
/// `error.downcast_ref::<DocumentSaveFailed>()`.
#[derive(Debug, Clone)]
pub struct DocumentSaveFailed {
    pub doc_id: DocumentId,
    pub path: PathBuf,
    message: String,
}

impl std::fmt::Display for DocumentSaveFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
pub type DocumentSavedEventFuture = BoxFuture<'static, DocumentSavedEventResult>;

#[derive(Debug)]
pub struct SavePoint {
    /// The view this savepoint is associated with
    pub view: ViewId,
    revert: Mutex<Transaction>,
}

#[derive(Debug, thiserror::Error)]
pub enum DocumentOpenError {
    #[error("path must be a regular file, symlink, or directory")]
    IrregularFile,
    #[error(transparent)]
    IoError(#[from] io::Error),
}

#[derive(Debug, Clone)]
pub struct PluginAnnotation {
    /// The plugin that drew it: `set_annotations` replaces only the caller's.
    pub plugin: String,
    pub char_idx: usize,
    pub text: String,
    pub style: Option<String>,
    pub fg: Option<String>,
    pub bg: Option<String>,
    pub offset: u16,
    pub is_line: bool,
    /// For virtual lines: which row index this belongs to (0-indexed).
    /// Multiple annotations with the same virt_line_idx will render on the same virtual line.
    pub virt_line_idx: Option<u16>,
    /// Alternate text to use when this annotation is "dropped" to a virtual line
    /// (e.g., elbow symbol instead of arrow for diagnostics on narrow terminals)
    pub dropped_text: Option<String>,
    /// Where an inline (not `is_line`) annotation goes on its line.
    pub align: AnnotationAlign,
}

/// Where an inline plugin annotation goes on its line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AnnotationAlign {
    /// After the end of the line (on a virtual line below when the line leaves too little
    /// room: it is "dropped").
    #[default]
    Eol,
    /// At the right edge of the window, over the text if the line reaches it.
    Right,
    /// After the end of the line while it fits in the window there, else at its right edge
    /// (a long line, or one scrolled sideways): never dropped, never out of view.
    EolOrRight,
}

/// How many places the changelist of a buffer keeps.
const CHANGELIST_LEN: usize = 100;

/// The places of the last changes of a buffer, oldest first, kept in step with the text
/// (`g;` / `g,`, Vim's changelist). A change on the line of the last one replaces it: typing
/// a line is one place.
#[derive(Debug, Default, Clone)]
pub struct Changelist {
    positions: Vec<usize>,
    /// Counts the changes: a window walking the list starts again from the newest after one.
    generation: u64,
}

impl Changelist {
    fn record(&mut self, changes: &helix_core::ChangeSet, text: RopeSlice) {
        let Some((from, _, _)) = changes.changes_iter().next() else {
            return;
        };
        let at = changes
            .map_pos(from, helix_core::Assoc::Before)
            .min(text.len_chars());
        // (a place where text is inserted moves with its text: a line added above it)
        for position in &mut self.positions {
            *position = changes.map_pos(*position, helix_core::Assoc::After);
        }
        let line = text.char_to_line(at);
        match self.positions.last_mut() {
            Some(last) if text.char_to_line((*last).min(text.len_chars())) == line => *last = at,
            _ => self.positions.push(at),
        }
        if self.positions.len() > CHANGELIST_LEN {
            self.positions.remove(0);
        }
        self.generation += 1;
    }

    /// The places, oldest first.
    pub fn positions(&self) -> &[usize] {
        &self.positions
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
}

pub struct Document {
    pub(crate) id: DocumentId,
    text: Rope,
    selections: HashMap<ViewId, Selection>,
    view_data: HashMap<ViewId, ViewData>,
    pub active_snippet: Option<ActiveSnippet>,

    /// Inlay hints annotations for the document, by view.
    ///
    /// To know if they're up-to-date, check the `id` field in `DocumentInlayHints`.
    pub(crate) inlay_hints: HashMap<ViewId, DocumentInlayHints>,
    /// Jump label overlays for each view.
    pub(crate) jump_labels: HashMap<ViewId, Vec<Overlay>>,
    pub plugin_annotations: HashMap<ViewId, Vec<PluginAnnotation>>,
    /// The panel a plugin shows next to a line, by view (`buffer:set_panel`).
    pub plugin_panels: HashMap<ViewId, crate::annotations::panel::PluginPanel>,
    /// Text plugins draw over blank cells, by view, sorted by line (`buffer:set_overlays`).
    pub plugin_overlays: HashMap<ViewId, Vec<PluginOverlay>>,
    /// Styles plugins give line numbers, by view (`buffer:set_line_number_styles`).
    pub plugin_line_numbers: HashMap<ViewId, Vec<PluginLineNumberStyle>>,
    /// Marks plugins put on the scrollbar (`buffer:set_scrollbar_marks`).
    pub plugin_scrollbar_marks: Vec<PluginScrollbarMark>,
    /// The window the cursor last moved in: the cursor was last where it is there.
    last_view: Option<ViewId>,
    /// Where the cursor was last, with the window's scroll, when that is not in a window
    /// any more (the window closed, or the file was opened again): a window showing the
    /// document for the first time starts there. Moved along by the edits since.
    last_position: Option<(Selection, ViewPosition)>,
    fold_container: HashMap<ViewId, FoldContainer>,
    /// LSP document highlights for each view, stored as char ranges.
    pub(crate) document_highlights: HashMap<ViewId, DocumentHighlights>,
    /// LSP code action hints for each view.
    pub(crate) code_action_hints: HashSet<ViewId>,
    /// Set to `true` when the document is updated, reset to `false` on the next inlay hints
    /// update from the LSP
    pub inlay_hints_oudated: bool,

    // Stores all the symbols of the Document.
    pub(crate) symbols: Option<DocumentSymbolCache>,
    /// Breadcrumb trail for each view showing this document.
    pub breadcrumbs: HashMap<ViewId, Breadcrumbs>,

    path: Option<PathBuf>,
    relative_path: OnceLock<Option<PathBuf>>,
    /// Lazily-computed workspace root for this document (the ancestor that contains a `.git` /
    /// `.svn` / `.jj` / `.helix`). Avoids per-call `find_workspace_in` ancestor walks for hot
    /// consumers like the statusline trust indicator, LSP launch, and DAP launch. Taken in
    /// `set_path` so save-as recomputes.
    workspace_root: OnceLock<PathBuf>,
    encoding: &'static encoding::Encoding,
    has_bom: bool,
    lossy_decode: bool,

    pub restore_cursor: bool,

    /// Current indent style.
    /// Gutter signs of plugins, by line.
    pub plugin_signs: Vec<PluginSign>,
    /// Gutter columns of plugins, in the order they are drawn on each side.
    pub plugin_gutters: Vec<PluginGutter>,
    /// Highlights of plugins.
    pub plugin_highlights: Vec<PluginHighlight>,
    /// Where the last changes were (`g;` / `g,`).
    pub changelist: Changelist,
    pub indent_style: IndentStyle,
    editor_config: EditorConfig,

    /// The document's default line ending.
    pub line_ending: LineEnding,

    pub syntax: Option<Syntax>,
    /// Changes whenever the syntax tree does (an edit reparsed, the language set): what is
    /// worked out from the tree can be kept until it changes (see [`Self::syntax_generation`]).
    syntax_generation: u64,
    /// Corresponding language scope name. Usually `source.<lang>`.
    pub language: Option<Arc<LanguageConfiguration>>,

    /// Pending changes since last history commit.
    changes: ChangeSet,
    /// State at last commit. Used for calculating reverts.
    old_state: Option<State>,
    /// Undo tree.
    // It can be used as a cell where we will take it out to get some parts of the history and put
    // it back as it separated from the edits. We could split out the parts manually but that will
    // be more troublesome.
    pub history: Cell<History>,
    pub config: Arc<dyn DynAccess<Config>>,

    savepoints: Vec<Weak<SavePoint>>,

    // Last time we wrote to the file. This will carry the time the file was last opened if there
    // were no saves.
    last_saved_time: SystemTime,

    last_saved_revision: usize,
    version: i32, // should be usize?
    pub(crate) modified_since_accessed: bool,

    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) language_servers: HashMap<LanguageServerName, Arc<Client>>,

    diff_handle: Option<DiffHandle>,
    version_control_head: Option<Arc<ArcSwap<Box<str>>>>,
    /// Contains blame information for each line in the file
    /// We store the Result because when we access the blame manually we want to log the error
    /// But if it is in the background we are just going to ignore the error
    pub file_blame: Option<anyhow::Result<helix_vcs::FileBlame>>,

    // when document was used for most-recent-used buffer picker
    pub focused_at: std::time::Instant,

    pub readonly: bool,
    /// A document that can't be changed at all (unlike `readonly`, which is about writing the
    /// file): every edit is refused, by any command, undo or plugin. The message says why
    /// (`The old version is read-only`).
    pub locked: Option<String>,
    /// An edit was refused since this was last taken (see `locked`): for the editor to say why.
    pub edit_refused: bool,
    /// The changes made since the side-by-side diff of this document was last worked out, all
    /// in one (see [`Document::track_diff_changes`]), for the diff to follow them until it is
    /// worked out again. `None` when not tracked, or when the changes could not be followed.
    diff_changes: Option<helix_core::ChangeSet>,
    /// The text the language servers have, while the document differs from it: changes were
    /// applied without telling them (the preview of a completion, see
    /// [`Document::apply_temporary`]). `None` when they are in step.
    unsent_base: Option<Rope>,
    /// The name shown for a document without a path (e.g. a historical version).
    pub title: Option<String>,

    pub previous_diagnostic_ids: HashMap<LanguageServerId, String>,

    /// Annotations for LSP document color swatches
    pub color_swatches: Option<DocumentColorSwatches>,
    /// Variable values of the stopped debuggee shown at the end of lines, in char order.
    pub dap_inline_values: Vec<InlineAnnotation>,
    /// Cached LSP document links for navigation (e.g. goto_file).
    pub document_links: Vec<DocumentLink>,
    /// LSP code lenses, ordered by position. Only filled when `editor.lsp.display-code-lenses`
    /// is enabled.
    pub code_lenses: Vec<CodeLens>,
    /// The document version `code_lenses` was requested for. Lens ranges, commands and resolve
    /// data are only valid for that version, even though `char_idx` follows edits.
    pub code_lenses_version: Option<i32>,
    /// Cancels the in-flight `textDocument/codeLens` request.
    pub code_lens_controller: TaskController,
    /// Cancels in-flight `codeLens/resolve` requests (they refer to indices in `code_lenses`).
    pub code_lens_resolve_controller: TaskController,
    /// The handle of the current batch of resolves; canceled with the controller.
    pub code_lens_resolve_handle: Option<helix_event::TaskHandle>,
    // NOTE: ideally this would live on the handler for color swatches. This is blocked on a
    // large refactor that would make `&mut Editor` available on the `DocumentDidChange` event.
    pub color_swatch_controller: TaskController,
    /// Ghost-text suggestions from the language server.
    pub inline_completions: crate::inline_completion::InlineCompletions,
    /// Per-view task controllers for canceling in-flight document highlight requests.
    pub document_highlight_controllers: HashMap<ViewId, TaskController>,
    /// Per-view task controllers for canceling in-flight code action requests.
    pub code_action_controllers: HashMap<ViewId, TaskController>,
    pub pull_diagnostic_controller: TaskController,
    pub document_link_controller: TaskController,
    pub document_symbols_controller: TaskController,

    /// Whether to render the welcome screen when opening the document
    pub is_welcome: bool,
    /// When fetching blame on-demand, if this field is `true` we request the blame for this document again
    pub is_blame_potentially_out_of_date: bool,
    // NOTE: this field should eventually go away - we should use the Editor's syn_loader instead
    // of storing a copy on every doc. Then we can remove the surrounding `Arc` and use the
    // `ArcSwap` directly.
    syn_loader: Arc<ArcSwap<syntax::Loader>>,
}

#[derive(Debug, Clone, Default)]
pub struct DocumentColorSwatches {
    pub color_swatches: Vec<InlineAnnotation>,
    pub colors: Vec<syntax::Highlight>,
    pub color_swatches_padding: Vec<InlineAnnotation>,
}

pub struct DocumentSymbolCache {
    pub tree: Vec<ThinDocumentSymbol>,
    pub offset_encoding: OffsetEncoding,
}

#[derive(Debug, Clone)]
pub struct ThinDocumentSymbol {
    pub name: Box<str>,
    pub kind: lsp::SymbolKind,
    pub range: lsp::Range,
    pub children: Option<Box<[Self]>>,
}

impl From<DocumentSymbol> for ThinDocumentSymbol {
    #[inline]
    fn from(symbol: DocumentSymbol) -> Self {
        Self {
            name: symbol.name.into(),
            kind: symbol.kind,
            range: symbol.range,
            children: symbol.children.map(|children| {
                let mut vec = Vec::with_capacity(children.len());
                vec.extend(children.into_iter().map(Self::from));
                vec.into_boxed_slice()
            }),
        }
    }
}

impl ThinDocumentSymbol {
    fn contains(outer: &lsp::Range, inner: &lsp::Range) -> bool {
        outer.start <= inner.start && inner.end <= outer.end
    }

    /// Build a hierarchy from a flat list of symbols (e.g. tree-sitter tags or
    /// an LSP `DocumentSymbolResponse::Flat`) by nesting each symbol inside the
    /// nearest preceding symbol whose range contains it.
    pub fn nest_flat(mut symbols: Vec<Self>) -> Vec<Self> {
        if symbols.is_empty() {
            return symbols;
        }

        // Sort by start position; on ties the larger (outer) range first so
        // that containment forms a proper tree.
        symbols.sort_by(|a, b| {
            a.range
                .start
                .cmp(&b.range.start)
                .then_with(|| b.range.end.cmp(&a.range.end))
        });

        fn finish(
            symbol: ThinDocumentSymbol,
            children: Vec<ThinDocumentSymbol>,
        ) -> ThinDocumentSymbol {
            let mut symbol = symbol;
            symbol.children = (!children.is_empty()).then(|| children.into_boxed_slice());
            symbol
        }

        let mut roots: Vec<ThinDocumentSymbol> = Vec::new();
        // Stack of symbols whose range contains every subsequently seen range,
        // accumulating their children as they are discovered.
        let mut stack: Vec<(ThinDocumentSymbol, Vec<ThinDocumentSymbol>)> = Vec::new();

        for symbol in symbols {
            loop {
                match stack.last() {
                    Some((top, _)) if Self::contains(&top.range, &symbol.range) => break,
                    None => break,
                    Some(_) => {}
                }
                let (sym, children) = stack.pop().expect("stack is non-empty here");
                let sym = finish(sym, children);
                match stack.last_mut() {
                    Some((_, siblings)) => siblings.push(sym),
                    None => roots.push(sym),
                }
            }
            stack.push((symbol, Vec::new()));
        }

        while let Some((sym, children)) = stack.pop() {
            let sym = finish(sym, children);
            match stack.last_mut() {
                Some((_, siblings)) => siblings.push(sym),
                None => roots.push(sym),
            }
        }

        roots
    }
}

/// Breadcrumb trail of symbols leading to the cursor, outermost first.
#[derive(Debug, Clone, Default)]
pub struct Breadcrumbs {
    crumbs: Vec<Crumb>,
    /// Whether outermost symbols were dropped to honor `breadcrumb.max-depth`.
    elided: bool,
}

impl Breadcrumbs {
    #[inline]
    pub fn push(&mut self, crumb: Crumb) {
        self.crumbs.push(crumb);
    }

    #[inline]
    pub fn clear(&mut self) {
        self.crumbs.clear();
        self.elided = false;
    }

    /// Drop the outermost symbols beyond `max_depth`, marking the trail as elided.
    #[inline]
    pub fn truncate_depth(&mut self, max_depth: usize) {
        if max_depth != 0 && self.crumbs.len() > max_depth {
            let excess = self.crumbs.len() - max_depth;
            self.crumbs.drain(0..excess);
            self.elided = true;
        }
    }

    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.crumbs.is_empty()
    }

    #[inline]
    #[must_use]
    pub const fn depth(&self) -> usize {
        self.crumbs.len()
    }

    #[inline]
    #[must_use]
    pub const fn elided(&self) -> bool {
        self.elided
    }

    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = &Crumb> {
        self.crumbs.iter()
    }
}

#[derive(Debug, Clone)]
pub struct Crumb {
    pub name: Box<str>,
    pub kind: lsp::SymbolKind,
}

impl From<&ThinDocumentSymbol> for Crumb {
    #[inline]
    fn from(symbol: &ThinDocumentSymbol) -> Self {
        Self {
            name: symbol.name.clone(),
            kind: symbol.kind,
        }
    }
}

/// Highlight ranges returned by LSP `textDocument/documentHighlight` for a view.
#[derive(Debug, Clone, Default)]
pub struct DocumentHighlights {
    pub ranges: Vec<std::ops::Range<usize>>,
}

#[derive(Debug, Clone)]
pub struct DocumentLink {
    /// Character offsets in the document for the link range.
    pub start: usize,
    pub end: usize,
    pub link: lsp::DocumentLink,
    pub language_server_id: LanguageServerId,
}

/// A code lens: a command shown along with the source text, such as "Run" or "3 references".
#[derive(Debug, Clone)]
pub struct CodeLens {
    /// Character offset of the start of the lens range, mapped through edits.
    pub char_idx: usize,
    /// The lens as sent by the server. Kept as is for `codeLens/resolve`, which needs its
    /// opaque `data`.
    pub lens: lsp::CodeLens,
    pub language_server_id: LanguageServerId,
    /// A resolve was already attempted (or is running): don't ask again for the same lens.
    pub resolve_attempted: bool,
}

impl Document {
    /// The code lenses that start on `line`.
    pub fn code_lenses_on_line(&self, line: usize) -> impl Iterator<Item = (usize, &CodeLens)> {
        let text = self.text();
        self.code_lenses
            .iter()
            .enumerate()
            .filter(move |(_, lens)| text.char_to_line(lens.char_idx.min(text.len_chars())) == line)
    }

    /// Whether the cached code lenses belong to the current text of the document.
    pub fn code_lenses_are_current(&self) -> bool {
        self.code_lenses_version == Some(self.version())
    }

    pub fn clear_code_lenses(&mut self) {
        self.code_lens_controller.cancel();
        self.code_lens_resolve_controller.cancel();
        self.code_lens_resolve_handle = None;
        self.code_lenses.clear();
        self.code_lenses_version = None;
    }

    /// Drops what the language servers computed for this document and cancels the requests for
    /// it still in flight: document links, color swatches, document highlights, code lenses, code
    /// action hints, symbols (and breadcrumbs), inline completions and inlay hints. For when the
    /// document's language servers change, so none of it stays on screen from a server that no
    /// longer serves the document (helix-editor/helix#15777). Diagnostics are kept: they are
    /// tracked per language server and cleared as such.
    pub fn clear_language_server_data(&mut self) {
        self.document_link_controller.cancel();
        self.document_links.clear();
        self.color_swatch_controller.cancel();
        self.color_swatches = None;
        self.clear_all_document_highlights();
        self.clear_code_lenses();
        self.clear_all_code_action_hints();
        self.document_symbols_controller.cancel();
        self.clear_document_symbols();
        self.inline_completions.clear();
        self.reset_all_inlay_hints();
        self.inlay_hints_oudated = true;
    }
}

/// Inlay hints for a single `(Document, View)` combo.
///
/// There are `*_inlay_hints` field for each kind of hints an LSP can send since we offer the
/// option to style theme differently in the theme according to the (currently supported) kinds
/// (`type`, `parameter` and the rest).
///
/// Inlay hints are always `InlineAnnotation`s, not overlays or line-ones: LSP may choose to place
/// them anywhere in the text and will sometime offer config options to move them where the user
/// wants them but it shouldn't be Helix who decides that so we use the most precise positioning.
///
/// The padding for inlay hints needs to be stored separately for before and after (the LSP spec
/// uses 'left' and 'right' but not all text is left to right so let's be correct) padding because
/// the 'before' padding must be added to a layer *before* the regular inlay hints and the 'after'
/// padding comes ... after.
#[derive(Debug, Clone)]
pub struct DocumentInlayHints {
    /// Identifier for the inlay hints stored in this structure. To be checked to know if they have
    /// to be recomputed on idle or not.
    pub id: DocumentInlayHintsId,

    /// Inlay hints of `TYPE` kind, if any.
    pub type_inlay_hints: Vec<InlineAnnotation>,

    /// Inlay hints of `PARAMETER` kind, if any.
    pub parameter_inlay_hints: Vec<InlineAnnotation>,

    /// Inlay hints that are neither `TYPE` nor `PARAMETER`.
    ///
    /// LSPs are not required to associate a kind to their inlay hints, for example Rust-Analyzer
    /// currently never does (February 2023) and the LSP spec may add new kinds in the future that
    /// we want to display even if we don't have some special highlighting for them.
    pub other_inlay_hints: Vec<InlineAnnotation>,

    /// Inlay hint padding. When creating the final `TextAnnotations`, the `before` padding must be
    /// added first, then the regular inlay hints, then the `after` padding.
    pub padding_before_inlay_hints: Vec<InlineAnnotation>,
    pub padding_after_inlay_hints: Vec<InlineAnnotation>,
}

impl DocumentInlayHints {
    /// Generate an empty list of inlay hints with the given ID.
    pub fn empty_with_id(id: DocumentInlayHintsId) -> Self {
        Self {
            id,
            type_inlay_hints: Vec::new(),
            parameter_inlay_hints: Vec::new(),
            other_inlay_hints: Vec::new(),
            padding_before_inlay_hints: Vec::new(),
            padding_after_inlay_hints: Vec::new(),
        }
    }
}

/// Associated with a [`Document`] and [`ViewId`], uniquely identifies the state of inlay hints for
/// for that document and view: if this changed since the last save, the inlay hints for the view
/// should be recomputed.
///
/// We can't store the `ViewOffset` instead of the first and last asked-for lines because if
/// softwrapping changes, the `ViewOffset` may not change while the displayed lines will.
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct DocumentInlayHintsId {
    /// First line for which the inlay hints were requested.
    pub first_line: usize,
    /// Last line for which the inlay hints were requested.
    pub last_line: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum LineBlameError<'a> {
    #[error("Not committed yet")]
    NotCommittedYet,
    #[error("Unable to get blame for line {0}: {1}")]
    NoFileBlame(u32, &'a anyhow::Error),
    #[error("The blame for this file is not ready yet. Try again in a few seconds")]
    NotReadyYet,
}

use std::{fmt, mem};
impl fmt::Debug for Document {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Document")
            .field("id", &self.id)
            .field("text", &self.text)
            .field("selections", &self.selections)
            .field("inlay_hints_oudated", &self.inlay_hints_oudated)
            .field("text_annotations", &self.inlay_hints)
            .field("view_data", &self.view_data)
            .field("path", &self.path)
            .field("encoding", &self.encoding)
            .field("restore_cursor", &self.restore_cursor)
            .field("syntax", &self.syntax)
            .field("language", &self.language)
            .field("changes", &self.changes)
            .field("old_state", &self.old_state)
            // .field("history", &self.history)
            .field("last_saved_time", &self.last_saved_time)
            .field("last_saved_revision", &self.last_saved_revision)
            .field("version", &self.version)
            .field("modified_since_accessed", &self.modified_since_accessed)
            .field("diagnostics", &self.diagnostics)
            // .field("language_server", &self.language_server)
            .field("fold_container", &self.fold_container)
            .finish()
    }
}

impl fmt::Debug for DocumentInlayHintsId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Much more agreable to read when debugging
        f.debug_struct("DocumentInlayHintsId")
            .field("lines", &(self.first_line..self.last_line))
            .finish()
    }
}

impl Editor {
    pub(crate) fn clear_doc_relative_paths(&mut self) {
        for doc in self.documents_mut() {
            doc.relative_path.take();
        }
    }
}

enum Encoder {
    Utf16Be,
    Utf16Le,
    EncodingRs(encoding::Encoder),
}

impl Encoder {
    fn from_encoding(encoding: &'static encoding::Encoding) -> Self {
        if encoding == encoding::UTF_16BE {
            Self::Utf16Be
        } else if encoding == encoding::UTF_16LE {
            Self::Utf16Le
        } else {
            Self::EncodingRs(encoding.new_encoder())
        }
    }

    fn encode_from_utf8(
        &mut self,
        src: &str,
        dst: &mut [u8],
        is_empty: bool,
    ) -> (encoding::EncoderResult, usize, usize) {
        if src.is_empty() {
            return (encoding::EncoderResult::InputEmpty, 0, 0);
        }
        let mut write_to_buf = |convert: fn(u16) -> [u8; 2]| {
            let to_write = src.char_indices().map(|(indice, char)| {
                let mut encoded: [u16; 2] = [0, 0];
                (
                    indice,
                    char.encode_utf16(&mut encoded)
                        .iter_mut()
                        .flat_map(|char| convert(*char))
                        .collect::<Vec<u8>>(),
                )
            });

            let mut total_written = 0usize;

            for (indice, utf16_bytes) in to_write {
                let character_size = utf16_bytes.len();

                if dst.len() <= (total_written + character_size) {
                    return (encoding::EncoderResult::OutputFull, indice, total_written);
                }

                for character in utf16_bytes {
                    dst[total_written] = character;
                    total_written += 1;
                }
            }

            (
                encoding::EncoderResult::InputEmpty,
                src.len(),
                total_written,
            )
        };

        match self {
            Self::Utf16Be => write_to_buf(u16::to_be_bytes),
            Self::Utf16Le => write_to_buf(u16::to_le_bytes),
            Self::EncodingRs(encoder) => {
                encoder.encode_from_utf8_without_replacement(src, dst, is_empty)
            }
        }
    }
}

// Apply BOM if encoding permit it, return the number of bytes written at the start of buf
fn apply_bom(encoding: &'static encoding::Encoding, buf: &mut [u8; BUF_SIZE]) -> usize {
    if encoding == encoding::UTF_8 {
        buf[0] = 0xef;
        buf[1] = 0xbb;
        buf[2] = 0xbf;
        3
    } else if encoding == encoding::UTF_16BE {
        buf[0] = 0xfe;
        buf[1] = 0xff;
        2
    } else if encoding == encoding::UTF_16LE {
        buf[0] = 0xff;
        buf[1] = 0xfe;
        2
    } else {
        0
    }
}

// The documentation and implementation of this function should be up-to-date with
// its sibling function, `to_writer()`.
//
/// Decodes a stream of bytes into UTF-8, returning a `Rope` and the
/// encoding it was decoded as with BOM information, and whether any bytes were invalid (and
/// replaced with U+FFFD). The optional `encoding` parameter can be used to override encoding
/// auto-detection.
pub fn from_reader<R: std::io::Read + ?Sized>(
    reader: &mut R,
    encoding: Option<&'static Encoding>,
) -> Result<(Rope, &'static Encoding, bool, bool), io::Error> {
    if encoding.is_none() {
        // Detect from the whole file, not just the first chunk.
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        let encoding = detect_encoding(&bytes, true);
        return from_reader(&mut bytes.as_slice(), Some(encoding));
    }

    // These two buffers are 8192 bytes in size each and are used as
    // intermediaries during the decoding process. Text read into `buf`
    // from `reader` is decoded into `buf_out` as UTF-8. Once either
    // `buf_out` is full or the end of the reader was reached, the
    // contents are appended to `builder`.
    let mut buf = [0u8; BUF_SIZE];
    let mut buf_out = [0u8; BUF_SIZE];
    let mut builder = RopeBuilder::new();

    let (encoding, has_bom, mut decoder, read) =
        read_and_detect_encoding(reader, encoding, &mut buf)?;

    let mut slice = &buf[..read];
    let mut is_empty = read == 0;

    // `RopeBuilder::append()` expects a `&str`, so this is the "real"
    // output buffer. When decoding, the number of bytes in the output
    // buffer will often exceed the number of bytes in the input buffer.
    // The `result` returned by `decode_to_str()` will state whether or
    // not that happened. The contents of `buf_str` is appended to
    // `builder` and it is reused for the next iteration of the decoding
    // loop.
    //
    // As it is possible to read less than the buffer's maximum from `read()`
    // even when the end of the reader has yet to be reached, the end of
    // the reader is determined only when a `read()` call returns `0`.
    //
    // SAFETY: `buf_out` is a zero-initialized array, thus it will always
    // contain valid UTF-8.
    let buf_str = unsafe { std::str::from_utf8_unchecked_mut(&mut buf_out[..]) };
    let mut total_written = 0usize;
    let mut lossy = false;
    loop {
        let mut total_read = 0usize;

        // An inner loop is necessary as it is possible that the input buffer
        // may not be completely decoded on the first `decode_to_str()` call
        // which would happen in cases where the output buffer is filled to
        // capacity.
        loop {
            let (result, read, written, replaced) = decoder.decode_to_str(
                &slice[total_read..],
                &mut buf_str[total_written..],
                is_empty,
            );

            // These variables act as the read and write cursors of `buf` and `buf_str` respectively.
            // They are necessary in case the output buffer fills before decoding of the entire input
            // loop is complete. Otherwise, the loop would endlessly iterate over the same `buf` and
            // the data inside the output buffer would be overwritten.
            total_read += read;
            total_written += written;
            lossy |= replaced;
            match result {
                encoding::CoderResult::InputEmpty => {
                    debug_assert_eq!(slice.len(), total_read);
                    break;
                }
                encoding::CoderResult::OutputFull => {
                    debug_assert!(slice.len() > total_read);
                    builder.append(&buf_str[..total_written]);
                    total_written = 0;
                }
            }
        }
        // Once the end of the stream is reached, the output buffer is
        // flushed and the loop terminates.
        if is_empty {
            debug_assert_eq!(reader.read(&mut buf)?, 0);
            builder.append(&buf_str[..total_written]);
            break;
        }

        // Once the previous input has been processed and decoded, the next set of
        // data is fetched from the reader. The end of the reader is determined to
        // be when exactly `0` bytes were read from the reader, as per the invariants
        // of the `Read` trait.
        let read = reader.read(&mut buf)?;
        slice = &buf[..read];
        is_empty = read == 0;
    }
    let rope = builder.finish();
    Ok((rope, encoding, has_bom, lossy))
}

pub fn read_to_string<R: std::io::Read + ?Sized>(
    reader: &mut R,
    encoding: Option<&'static Encoding>,
) -> Result<(String, &'static Encoding, bool), Error> {
    let mut buf = [0u8; BUF_SIZE];

    let (encoding, has_bom, mut decoder, read) =
        read_and_detect_encoding(reader, encoding, &mut buf)?;

    let mut slice = &buf[..read];
    let mut is_empty = read == 0;
    let mut buf_string = String::with_capacity(buf.len());

    loop {
        let mut total_read = 0usize;

        loop {
            let (result, read, ..) =
                decoder.decode_to_string(&slice[total_read..], &mut buf_string, is_empty);

            total_read += read;

            match result {
                encoding::CoderResult::InputEmpty => {
                    debug_assert_eq!(slice.len(), total_read);
                    break;
                }
                encoding::CoderResult::OutputFull => {
                    debug_assert!(slice.len() > total_read);
                    buf_string.reserve(buf.len())
                }
            }
        }

        if is_empty {
            debug_assert_eq!(reader.read(&mut buf)?, 0);
            break;
        }

        let read = reader.read(&mut buf)?;
        slice = &buf[..read];
        is_empty = read == 0;
    }
    Ok((buf_string, encoding, has_bom))
}

/// Reads the first chunk from a Reader into the given buffer
/// and detects the encoding.
///
/// By default, the encoding of the text is auto-detected by
/// `encoding_rs` for_bom, and if it fails, from `chardetng`
/// crate which requires sample data from the reader.
/// As a manual override to this auto-detection is possible, the
/// same data is read into `buf` to ensure symmetry in the upcoming
/// loop.
fn read_and_detect_encoding<R: std::io::Read + ?Sized>(
    reader: &mut R,
    encoding: Option<&'static Encoding>,
    buf: &mut [u8],
) -> Result<(&'static Encoding, bool, encoding::Decoder, usize), io::Error> {
    let read = reader.read(buf)?;
    let buf = &buf[..read];
    let encoding = encoding.unwrap_or_else(|| detect_encoding(buf, read == 0));
    // Only strip a BOM that matches the encoding.
    let has_bom = Encoding::for_bom(buf).is_some_and(|(bom, _)| bom == encoding);
    let decoder = if has_bom {
        encoding.new_decoder_with_bom_removal()
    } else {
        encoding.new_decoder_without_bom_handling()
    };

    Ok((encoding, has_bom, decoder, read))
}

fn detect_encoding(buf: &[u8], last: bool) -> &'static Encoding {
    Encoding::for_bom(buf).map_or_else(
        || {
            let mut encoding_detector =
                chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Allow);
            encoding_detector.feed(buf, last);
            encoding_detector.guess(None, chardetng::Utf8Detection::Allow)
        },
        |(encoding, _bom_size)| encoding,
    )
}

// The documentation and implementation of this function should be up-to-date with
// its sibling function, `from_reader()`.
//
/// Encodes the text inside `rope` into the given `encoding` and writes the
/// encoded output into `writer.` Fails on a character the encoding can't represent,
/// possibly after writing part of the output.
pub async fn to_writer<'a, W: tokio::io::AsyncWriteExt + Unpin + ?Sized>(
    writer: &'a mut W,
    encoding_with_bom_info: (&'static Encoding, bool),
    rope: &'a Rope,
) -> Result<(), Error> {
    // Text inside a `Rope` is stored as non-contiguous blocks of data called
    // chunks. The absolute size of each chunk is unknown, thus it is impossible
    // to predict the end of the chunk iterator ahead of time. Instead, it is
    // determined by filtering the iterator to remove all empty chunks and then
    // appending an empty chunk to it. This is valuable for detecting when all
    // chunks in the `Rope` have been iterated over in the subsequent loop.
    let (encoding, has_bom) = encoding_with_bom_info;

    let iter = rope
        .chunks()
        .filter(|c| !c.is_empty())
        .chain(std::iter::once(""));
    let mut buf = [0u8; BUF_SIZE];

    let mut total_written = if has_bom {
        apply_bom(encoding, &mut buf)
    } else {
        0
    };

    let mut encoder = Encoder::from_encoding(encoding);

    for chunk in iter {
        let is_empty = chunk.is_empty();
        let mut total_read = 0usize;

        // An inner loop is necessary as it is possible that the input buffer
        // may not be completely encoded on the first `encode_from_utf8()` call
        // which would happen in cases where the output buffer is filled to
        // capacity.
        loop {
            let (result, read, written, ..) =
                encoder.encode_from_utf8(&chunk[total_read..], &mut buf[total_written..], is_empty);

            // These variables act as the read and write cursors of `chunk` and `buf` respectively.
            // They are necessary in case the output buffer fills before encoding of the entire input
            // loop is complete. Otherwise, the loop would endlessly iterate over the same `chunk` and
            // the data inside the output buffer would be overwritten.
            total_read += read;
            total_written += written;
            match result {
                encoding::EncoderResult::InputEmpty => {
                    debug_assert_eq!(chunk.len(), total_read);
                    debug_assert!(buf.len() >= total_written);
                    break;
                }
                encoding::EncoderResult::OutputFull => {
                    debug_assert!(chunk.len() > total_read);
                    writer.write_all(&buf[..total_written]).await?;
                    total_written = 0;
                }
                encoding::EncoderResult::Unmappable(c) => {
                    bail!(
                        "{c:?} (U+{:04X}) can't be encoded as {}",
                        c as u32,
                        encoding.name()
                    );
                }
            }
        }

        // Once the end of the iterator is reached, the output buffer is
        // flushed and the outer loop terminates.
        if is_empty {
            writer.write_all(&buf[..total_written]).await?;
            writer.flush().await?;
            break;
        }
    }

    Ok(())
}

/// Unfolds the folds a range of `selection` starts or ends in.
///
/// This runs on every selection change (every cursor motion), and unfolding re-normalizes all of
/// the view's folds: only do it when a range really is in a fold, which a lookup tells cheaply.
fn unfold_selection(container: &mut FoldContainer, text: RopeSlice, selection: &Selection) {
    let in_fold = |line: usize| {
        container
            .superest_fold_containing(line, |fold| fold.start.line..=fold.end.line)
            .is_some()
    };
    let unfold = selection.iter().any(|range| {
        let (start, end) = range.line_range(text);
        in_fold(start) || in_fold(end)
    });
    if unfold {
        container.remove_by_selection(text, selection);
    }
}

fn take_with<T, F>(mut_ref: &mut T, f: F)
where
    T: Default,
    F: FnOnce(T) -> T,
{
    *mut_ref = f(mem::take(mut_ref));
}

use helix_lsp::{lsp, Client, LanguageServerId, LanguageServerName, OffsetEncoding};
use helix_stdx::Url;

impl Document {
    pub fn from(
        text: Rope,
        encoding_with_bom_info: Option<(&'static Encoding, bool)>,
        config: Arc<dyn DynAccess<Config>>,
        syn_loader: Arc<ArcSwap<syntax::Loader>>,
    ) -> Self {
        let (encoding, has_bom) = encoding_with_bom_info.unwrap_or((encoding::UTF_8, false));
        let line_ending = config.load().default_line_ending.into();
        let changes = ChangeSet::new(text.slice(..));
        let old_state = None;

        Self {
            id: DocumentId::default(),
            active_snippet: None,
            path: None,
            relative_path: OnceLock::new(),
            workspace_root: OnceLock::new(),
            encoding,
            has_bom,
            lossy_decode: false,
            text,
            selections: HashMap::default(),
            inlay_hints: HashMap::default(),
            fold_container: HashMap::default(),
            inlay_hints_oudated: false,
            view_data: Default::default(),
            plugin_signs: Vec::new(),
            plugin_gutters: Vec::new(),
            plugin_highlights: Vec::new(),
            changelist: Changelist::default(),
            indent_style: DEFAULT_INDENT,
            editor_config: EditorConfig::default(),
            line_ending,
            restore_cursor: false,
            syntax: None,
            syntax_generation: 0,
            language: None,
            changes,
            old_state,
            diagnostics: Vec::new(),
            version: 0,
            history: Cell::new(History::default()),
            savepoints: Vec::new(),
            last_saved_time: SystemTime::now(),
            last_saved_revision: 0,
            modified_since_accessed: false,
            language_servers: HashMap::new(),
            diff_handle: None,
            config,
            version_control_head: None,
            focused_at: std::time::Instant::now(),
            readonly: false,
            locked: None,
            edit_refused: false,
            diff_changes: None,
            unsent_base: None,
            title: None,
            jump_labels: HashMap::new(),
            plugin_annotations: HashMap::new(),
            plugin_panels: HashMap::new(),
            plugin_overlays: HashMap::new(),
            plugin_line_numbers: HashMap::new(),
            plugin_scrollbar_marks: Vec::new(),
            last_view: None,
            last_position: None,
            document_highlights: HashMap::new(),
            code_action_hints: HashSet::new(),
            color_swatches: None,
            dap_inline_values: Vec::new(),
            document_links: Vec::new(),
            code_lenses: Vec::new(),
            code_lenses_version: None,
            code_lens_controller: TaskController::new(),
            code_lens_resolve_controller: TaskController::new(),
            code_lens_resolve_handle: None,
            color_swatch_controller: TaskController::new(),
            inline_completions: Default::default(),
            is_welcome: false,
            file_blame: None,
            is_blame_potentially_out_of_date: false,
            document_highlight_controllers: HashMap::new(),
            code_action_controllers: HashMap::new(),
            syn_loader,
            previous_diagnostic_ids: HashMap::new(),
            pull_diagnostic_controller: TaskController::new(),
            document_link_controller: TaskController::new(),
            symbols: None,
            document_symbols_controller: TaskController::new(),
            breadcrumbs: HashMap::new(),
        }
    }

    pub fn should_request_full_file_blame(&mut self, auto_fetch: bool) -> bool {
        if auto_fetch {
            true
        } else {
            self.is_blame_potentially_out_of_date
        }
    }

    pub fn default(
        config: Arc<dyn DynAccess<Config>>,
        syn_loader: Arc<ArcSwap<syntax::Loader>>,
    ) -> Self {
        let line_ending: LineEnding = config.load().default_line_ending.into();
        let text = Rope::from(line_ending.as_str());
        Self::from(text, None, config, syn_loader)
    }

    pub fn with_welcome(mut self) -> Self {
        self.is_welcome = true;
        self
    }

    // TODO: async fn?
    /// Create a new document from `path`. Encoding is auto-detected, but it can be manually
    /// overwritten with the `encoding` parameter.
    pub fn open(
        path: &Path,
        mut encoding: Option<&'static Encoding>,
        detect_language: bool,
        config: Arc<dyn DynAccess<Config>>,
        syn_loader: Arc<ArcSwap<syntax::Loader>>,
    ) -> Result<Self, DocumentOpenError> {
        // If the path is not a regular file (e.g.: /dev/random) it should not be opened.
        if path.metadata().is_ok_and(|metadata| !metadata.is_file()) {
            return Err(DocumentOpenError::IrregularFile);
        }

        let editor_config = if config.load().editor_config {
            EditorConfig::find(path)
        } else {
            EditorConfig::default()
        };
        encoding = encoding.or(editor_config.encoding);

        // Open the file if it exists, otherwise assume it is a new file (and thus empty).
        let (rope, encoding, has_bom, lossy_decode) = if path.exists() {
            let mut file = std::fs::File::open(path)?;
            from_reader(&mut file, encoding)?
        } else {
            let line_ending = editor_config
                .line_ending
                .unwrap_or_else(|| config.load().default_line_ending.into());
            let encoding = encoding.unwrap_or(encoding::UTF_8);
            // `charset = utf-8-bom`: a new file starts with the mark.
            let has_bom =
                encoding == encoding::UTF_8 && editor_config.byte_order_mark.unwrap_or(false);
            (Rope::from(line_ending.as_str()), encoding, has_bom, false)
        };

        let loader = syn_loader.load();
        let mut doc = Self::from(rope, Some((encoding, has_bom)), config, syn_loader);
        doc.lossy_decode = lossy_decode;

        // set the path and try detecting the language
        doc.set_path(Some(path));
        if detect_language {
            doc.detect_language(&loader);
        }

        doc.editor_config = editor_config;
        doc.detect_indent_and_line_ending();
        doc.restore_undo_history();

        Ok(doc)
    }

    /// With persistent undo on, brings back the undo history kept when the file was last
    /// saved, if it still holds the text it was saved with.
    fn restore_undo_history(&mut self) {
        let config = self.config.load();
        if !config.persistence.undo {
            return;
        }
        let Some(path) = self.path.clone() else {
            return;
        };
        let dir = crate::persistence::undo_dir(config.persistence.undo_dir.as_deref());
        let Some(saved) = crate::persistence::read_undo(&dir, &path, &self.text) else {
            return;
        };
        match History::from_saved(&saved, self.text.len_chars()) {
            Some(history) => {
                let revision = history.current_revision();
                self.history.set(history);
                self.last_saved_revision = revision;
            }
            None => log::warn!(
                "ignoring the undo history of {}: it does not fit the file",
                path.display()
            ),
        }
    }

    /// The same as [`format`], but only returns formatting changes if auto-formatting
    /// is configured.
    pub fn auto_format(
        &self,
        editor: &Editor,
    ) -> Option<BoxFuture<'static, Result<Transaction, FormatterError>>> {
        if self.language_config()?.auto_format {
            self.format_with(editor, false)
        } else {
            None
        }
    }

    /// If supported, returns the changes that should be applied to this document in order
    /// to format it nicely.
    // We can't use anyhow::Result here since the output of the future has to be
    // clonable to be used as shared future. So use a custom error type.
    pub fn format(
        &self,
        editor: &Editor,
    ) -> Option<BoxFuture<'static, Result<Transaction, FormatterError>>> {
        self.format_with(editor, true)
    }

    /// Like [`Document::format`], but without a formatter the document is only re-indented if
    /// `reindent` is set. Formatting on save doesn't re-indent.
    fn format_with(
        &self,
        editor: &Editor,
        reindent: bool,
    ) -> Option<BoxFuture<'static, Result<Transaction, FormatterError>>> {
        if let Some((fmt_cmd, fmt_args, timeout_secs)) = self
            .language_config()
            .and_then(|c| c.formatter.as_ref())
            .and_then(|formatter| {
                Some((
                    helix_stdx::env::which(&formatter.command).ok()?,
                    &formatter.args,
                    formatter.timeout_secs(),
                ))
            })
        {
            log::debug!(
                "formatting '{}' with command '{}', args {fmt_args:?}",
                self.display_name(),
                fmt_cmd.display(),
            );
            use std::process::Stdio;
            let text = self.text().clone();

            let mut process = tokio::process::Command::new(&fmt_cmd);

            if let Some(doc_dir) = self.path.as_ref().and_then(|path| path.parent()) {
                process.current_dir(doc_dir);
            }

            let args = match fmt_args
                .iter()
                .map(|content| expansion::expand(editor, Token::expand(content)))
                .collect::<Result<Vec<_>, _>>()
            {
                Ok(args) => args,
                Err(err) => {
                    log::error!("Failed to expand formatter arguments: {err}");
                    return None;
                }
            };

            process
                .args(args.iter().map(AsRef::as_ref))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                // A formatter that is abandoned (timeout, closed document) must not linger.
                .kill_on_drop(true);

            let run_formatter = async move {
                let mut process = process
                    .spawn()
                    .map_err(|e| FormatterError::SpawningFailed {
                        command: fmt_cmd.to_string_lossy().into(),
                        error: e.kind(),
                    })?;

                let mut stdin = process.stdin.take().ok_or(FormatterError::BrokenStdin)?;
                let input_text = text.clone();
                let input_task = tokio::spawn(async move {
                    to_writer(&mut stdin, (encoding::UTF_8, false), &input_text).await
                    // Note that `stdin` is dropped here, causing the pipe to close. This can
                    // avoid a deadlock with `wait_with_output` below if the process is waiting on
                    // stdin to close before exiting.
                });
                let (input_result, output_result) = tokio::join! {
                    input_task,
                    process.wait_with_output(),
                };
                let _ = input_result.map_err(|_| FormatterError::BrokenStdin)?;
                let output = output_result.map_err(|_| FormatterError::WaitForOutputFailed)?;

                if !output.status.success() {
                    if !output.stderr.is_empty() {
                        let err = String::from_utf8_lossy(&output.stderr).to_string();
                        log::error!("Formatter error: {}", err);
                        return Err(FormatterError::NonZeroExitStatus(Some(err)));
                    }

                    return Err(FormatterError::NonZeroExitStatus(None));
                } else if !output.stderr.is_empty() {
                    log::debug!(
                        "Formatter printed to stderr: {}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                }

                let str = std::str::from_utf8(&output.stdout)
                    .map_err(|_| FormatterError::InvalidUtf8Output)?;

                Ok(helix_core::diff::compare_ropes(&text, &Rope::from(str)))
            };
            let formatting_future = async move {
                tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), run_formatter)
                    .await
                    .map_err(|_| FormatterError::Timeout(timeout_secs))?
            };
            return Some(formatting_future.boxed());
        };

        let text = self.text.clone();
        if let Some(language_server) = self
            .language_servers_with_feature(LanguageServerFeature::Format)
            .next()
        {
            let offset_encoding = language_server.offset_encoding();
            if let Some(request) = language_server.text_document_formatting(
                self.identifier(),
                lsp::FormattingOptions {
                    tab_size: self.tab_width() as u32,
                    insert_spaces: matches!(self.indent_style, IndentStyle::Spaces(_)),
                    ..Default::default()
                },
                None,
            ) {
                let fut = async move {
                    let edits = request
                        .await
                        .unwrap_or_else(|e| {
                            log::warn!("LSP formatting failed: {}", e);
                            Default::default()
                        })
                        .unwrap_or_default();
                    Ok(helix_lsp::util::generate_transaction_from_edits(
                        &text,
                        edits,
                        offset_encoding,
                    ))
                };
                return Some(fut.boxed());
            }
        }

        if !reindent {
            return None;
        }
        // Without a formatter, fix the indentation using the indent query.
        let syntax = self.syntax.as_ref()?;
        let loader = self.syn_loader.load_full();
        let query = loader.indent_query(syntax.root_language())?;
        let changes = helix_core::indent::treesitter_format_changes(
            query,
            syntax,
            &loader,
            &self.indent_style,
            self.tab_width(),
            text.slice(..),
        );
        let transaction = helix_core::Transaction::change(&text, changes.into_iter());
        Some(async move { Ok(transaction) }.boxed())
    }

    pub fn save<P: Into<PathBuf>>(
        &mut self,
        path: Option<P>,
        force: bool,
    ) -> Result<
        impl Future<Output = Result<DocumentSavedEvent, anyhow::Error>> + 'static + Send,
        anyhow::Error,
    > {
        let path = path.map(|path| path.into());
        self.save_impl(path, force)

        // futures_util::future::Ready<_>,
    }

    /// The `Document`'s text is encoded according to its encoding and written to the file located
    /// at its `path()`.
    fn save_impl(
        &mut self,
        path: Option<PathBuf>,
        force: bool,
    ) -> Result<
        impl Future<Output = Result<DocumentSavedEvent, anyhow::Error>> + 'static + Send,
        anyhow::Error,
    > {
        log::debug!(
            "submitting save of doc '{:?}'",
            self.path().map(|path| path.to_string_lossy())
        );

        // we clone and move text + path into the future so that we asynchronously save the current
        // state without blocking any further edits.
        let text = self.text().clone();

        if self.lossy_decode && !force {
            bail!(
                "invalid {} bytes were replaced with U+FFFD; use :w! to save anyway",
                self.encoding.name()
            );
        }

        let path = match path {
            Some(path) => helix_stdx::path::canonicalize(path),
            None => {
                if self.path.is_none() {
                    bail!("Can't save with no path set!");
                }
                self.path.as_ref().unwrap().clone()
            }
        };

        let identifier = self.path().map(|_| self.identifier());
        let language_servers: Vec<_> = self.language_servers.values().cloned().collect();

        // mark changes up to now as saved
        let current_rev = self.get_current_revision();
        let doc_id = self.id();
        let atomic_save = self.config.load().atomic_save;

        let encoding_with_bom_info = (self.encoding, self.has_bom);
        let check_mtime = !force && self.path.as_ref() == Some(&path);
        let last_saved_time = self.last_saved_time;
        let failed_path = path.clone();
        // Persistent undo: the history as it is now, written once the text is. Not with
        // uncommitted changes (a save in insert mode): the saved text would not be the
        // history's current state.
        let undo = {
            let config = self.config.load();
            (config.persistence.undo && self.changes.is_empty()).then(|| {
                let history = self.history.take();
                let saved = history.to_saved();
                self.history.set(history);
                (
                    crate::persistence::undo_dir(config.persistence.undo_dir.as_deref()),
                    saved,
                )
            })
        };

        // We encode the file according to the `Document`'s encoding.
        let future = async move {
            use tokio::fs;
            // Find unmappable characters before the file is truncated. UTF-8 and UTF-16 can
            // encode any character.
            if encoding_with_bom_info.0.output_encoding() != encoding::UTF_8 {
                to_writer(&mut tokio::io::sink(), encoding_with_bom_info, &text).await?;
            }
            if let Some(parent) = path.parent() {
                // TODO: display a prompt asking the user if the directories should be created
                if !parent.exists() {
                    if force {
                        std::fs::DirBuilder::new().recursive(true).create(parent)?;
                    } else {
                        bail!("can't save file, parent directory does not exist (use :w! to create it)");
                    }
                }
            }

            // Protect against overwriting changes made externally
            if check_mtime {
                if let Ok(metadata) = fs::metadata(&path).await {
                    if let Ok(mtime) = metadata.modified() {
                        if last_saved_time < mtime {
                            bail!("file modified by an external process, use :w! to overwrite");
                        }
                    }
                }
            }
            let write_path = tokio::fs::read_link(&path)
                .await
                .ok()
                .and_then(|p| {
                    if p.is_relative() {
                        path.parent().map(|parent| parent.join(p))
                    } else {
                        Some(p)
                    }
                })
                .unwrap_or_else(|| path.clone());

            if readonly(&write_path) {
                bail!(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Path is read only"
                ));
            }

            // Assume it is a hardlink to prevent data loss if the metadata cant be read (e.g. on certain Windows configurations)
            let is_hardlink = helix_stdx::faccess::hardlink_count(&write_path).unwrap_or(2) > 1;
            let is_symlink = match tokio::fs::symlink_metadata(&write_path).await {
                Ok(meta) => meta.is_symlink(),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
                Err(err) => return Err(err.into()),
            };
            let must_copy = is_hardlink || is_symlink;
            let backup = if path.exists() && atomic_save {
                let path_ = write_path.clone();
                // hacks: we use tempfile to handle the complex task of creating
                // non clobbered temporary path for us we don't want
                // the whole automatically delete path on drop thing
                // since the path doesn't exist yet, we just want
                // the path
                tokio::task::spawn_blocking(move || -> Option<PathBuf> {
                    let mut builder = tempfile::Builder::new();
                    builder.prefix(path_.file_name()?).suffix(".bck");

                    let backup_path = if must_copy {
                        builder
                            .make_in(path_.parent()?, |backup| std::fs::copy(&path_, backup))
                            .ok()?
                            .into_temp_path()
                    } else {
                        builder
                            .make_in(path_.parent()?, |backup| std::fs::rename(&path_, backup))
                            .ok()?
                            .into_temp_path()
                    };

                    backup_path.keep().ok()
                })
                .await
                .ok()
                .flatten()
            } else {
                None
            };

            let write_result: anyhow::Result<_> = async {
                let mut dst = tokio::fs::File::create(&write_path).await?;
                to_writer(&mut dst, encoding_with_bom_info, &text).await?;
                // Ignore ENOTSUP/EOPNOTSUPP (Operation not supported) errors from sync_all()
                // This is known to occur on SMB filesystems on macOS where fsync is not supported
                match dst.sync_all().await {
                    Ok(_) => (),
                    Err(err) if err.kind() == io::ErrorKind::Unsupported => (),
                    // Some extra OS errors are thrown on macOS for example if fsync is not
                    // available for this filesystem. NOTE: on macOS, ENOTSUP and EOPNOTSUPP are
                    // not the same code, so we need to suppress the unreachable_patterns lint on
                    // Unix generally.
                    #[allow(unreachable_patterns)]
                    #[cfg(unix)]
                    Err(err)
                        if matches!(err.raw_os_error(), Some(libc::ENOTSUP | libc::EOPNOTSUPP)) => {
                    }
                    Err(err) => return Err(err.into()),
                }
                Ok(())
            }
            .await;

            let save_time = match fs::metadata(&write_path).await {
                Ok(metadata) => metadata.modified().map_or(SystemTime::now(), |mtime| mtime),
                Err(_) => SystemTime::now(),
            };

            if let Some(backup) = backup {
                if must_copy {
                    let mut delete = true;
                    if write_result.is_err() {
                        // Restore backup
                        let _ = tokio::fs::copy(&backup, &write_path).await.map_err(|e| {
                            delete = false;
                            log::error!("Failed to restore backup on write failure: {e}")
                        });
                    }

                    if delete {
                        // Delete backup
                        let _ = tokio::fs::remove_file(backup)
                            .await
                            .map_err(|e| log::error!("Failed to remove backup file on write: {e}"));
                    }
                } else if write_result.is_err() {
                    // restore backup
                    let _ = tokio::fs::rename(&backup, &write_path)
                        .await
                        .map_err(|e| log::error!("Failed to restore backup on write failure: {e}"));
                } else {
                    // copy metadata and delete backup
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = copy_metadata(&backup, &write_path)
                            .map_err(|e| log::error!("Failed to copy metadata on write: {e}"));
                        let _ = std::fs::remove_file(backup)
                            .map_err(|e| log::error!("Failed to remove backup file on write: {e}"));
                    })
                    .await;
                }
            }

            write_result?;

            if let Some((dir, history)) = undo {
                let (undo_path, undo_text) = (path.clone(), text.clone());
                // A failed undo write leaves the save as it is.
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(err) =
                        crate::persistence::write_undo(&dir, &undo_path, &undo_text, history)
                    {
                        log::warn!(
                            "failed to write the undo history of {}: {err}",
                            undo_path.display()
                        );
                    }
                })
                .await;
            }

            let event = DocumentSavedEvent {
                revision: current_rev,
                save_time,
                doc_id,
                path,
                text: text.clone(),
            };

            for language_server in language_servers {
                if !language_server.is_initialized() {
                    continue;
                }
                if let Some(id) = identifier.clone() {
                    language_server.text_document_did_save(id, &text);
                }
            }

            Ok(event)
        };

        // A failure says which document and path it is about (`DocumentSaveFailed`).
        Ok(async move {
            future.await.map_err(|error| {
                let failure = DocumentSaveFailed {
                    doc_id,
                    path: failed_path,
                    message: error.to_string(),
                };
                error.context(failure)
            })
        })
    }

    /// Detect the programming language based on the file type.
    pub fn detect_language(&mut self, loader: &syntax::Loader) {
        self.set_language(self.detect_language_config(loader), loader);
    }

    /// Detect the programming language based on the file type.
    pub fn detect_language_config(
        &self,
        loader: &syntax::Loader,
    ) -> Option<Arc<syntax::config::LanguageConfiguration>> {
        let language = loader
            .language_for_filename(self.path.as_ref()?)
            .or_else(|| loader.language_for_shebang(self.text().slice(..)))?;

        Some(loader.language(language).config().clone())
    }

    /// Detect the indentation used in the file, or otherwise defaults to the language indentation
    /// configured in `languages.toml`, with a fallback to tabs if it isn't specified. Line ending
    /// is likewise auto-detected, and will remain unchanged if no line endings were detected.
    pub fn detect_indent_and_line_ending(&mut self) {
        self.indent_style = if let Some(indent_style) = self.editor_config.indent_style {
            indent_style
        } else {
            let detected = auto_detect_indent_style(&self.text).unwrap_or_else(|| {
                self.language_config()
                    .and_then(|config| config.indent.as_ref())
                    .map_or(DEFAULT_INDENT, |config| IndentStyle::from_str(&config.unit))
            });
            // `indent_size` without `indent_style`: the width of the spaces, whichever the
            // file (or its language) indents with.
            match (detected, self.editor_config.indent_width) {
                (IndentStyle::Spaces(_), Some(width)) => IndentStyle::Spaces(width.get()),
                (detected, _) => detected,
            }
        };
        if let Some(line_ending) = self
            .editor_config
            .line_ending
            .or_else(|| auto_detect_line_ending(&self.text))
        {
            self.line_ending = line_ending;
        }
    }

    pub fn detect_editor_config(&mut self) {
        if self.config.load().editor_config {
            if let Some(path) = self.path.as_ref() {
                self.editor_config = EditorConfig::find(path);
            }
        }
    }

    /// Reads the `.editorconfig` files again (one changed, or the `editor-config` option) and,
    /// when what applies to the document changed, applies it: the indentation and the line
    /// ending are detected again (a style set with `:indent-style` then gives way). Whether
    /// it changed.
    pub fn refresh_editor_config(&mut self) -> bool {
        let editor_config = match self.path.as_ref() {
            Some(path) if self.config.load().editor_config => EditorConfig::find(path),
            _ => EditorConfig::default(),
        };
        if editor_config == self.editor_config {
            return false;
        }
        self.editor_config = editor_config;
        self.detect_indent_and_line_ending();
        true
    }

    pub fn pickup_last_saved_time(&mut self) {
        self.last_saved_time = match self.path() {
            Some(path) => match path.metadata() {
                Ok(metadata) => match metadata.modified() {
                    Ok(mtime) => mtime,
                    Err(err) => {
                        log::debug!("Could not fetch file system's mtime, falling back to current system time: {}", err);
                        SystemTime::now()
                    }
                },
                Err(err) => {
                    log::debug!("Could not fetch file system's mtime, falling back to current system time: {}", err);
                    SystemTime::now()
                }
            },
            None => SystemTime::now(),
        };
    }

    /// Return the last saved time of the document.
    pub fn get_last_saved_time(&self) -> SystemTime {
        self.last_saved_time
    }

    // Detect if the file is readonly and change the readonly field if necessary (unix only)
    pub fn detect_readonly(&mut self) {
        // Allows setting the flag for files the user cannot modify, like root files
        self.readonly = match &self.path {
            None => false,
            Some(p) => readonly(p),
        };
    }

    /// Reload the document from its path.
    pub fn reload(
        &mut self,
        view: &mut View,
        provider_registry: &DiffProviderRegistry,
        trust_full: bool,
    ) -> Result<(), Error> {
        let encoding = self.encoding;
        let path = match self.path() {
            None => return Ok(()),
            Some(path) => match path.exists() {
                true => path.to_owned(),
                false => bail!("can't find file to reload from {:?}", self.display_name()),
            },
        };

        // Once we have a valid path we check if its readonly status has changed
        self.detect_readonly();

        let mut file = std::fs::File::open(&path)?;
        let (rope, _, has_bom, lossy_decode) = from_reader(&mut file, Some(encoding))?;
        self.has_bom = has_bom;
        self.lossy_decode = lossy_decode;

        // Calculate the difference between the buffer and source text, and apply it.
        // This is not considered a modification of the contents of the file regardless
        // of the encoding.
        let transaction = helix_core::diff::compare_ropes(self.text(), &rope);
        self.apply(&transaction, view.id);
        self.append_changes_to_history(view);
        self.reset_modified();
        self.pickup_last_saved_time();
        self.detect_indent_and_line_ending();

        match provider_registry.get_diff_base(&path, trust_full) {
            Some(diff_base) => self.set_diff_base(diff_base),
            None => self.diff_handle = None,
        }

        self.version_control_head = provider_registry.get_current_head_name(&path, trust_full);

        Ok(())
    }

    /// Sets the [`Document`]'s encoding with the encoding correspondent to `label`.
    pub fn set_encoding(&mut self, label: &str) -> Result<(), Error> {
        let encoding =
            Encoding::for_label(label.as_bytes()).ok_or_else(|| anyhow!("unknown encoding"))?;

        self.encoding = encoding;

        Ok(())
    }

    /// Returns the [`Document`]'s current encoding.
    pub fn encoding(&self) -> &'static Encoding {
        self.encoding
    }

    /// sets the document path without sending events to various
    /// observers (like LSP), in most cases `Editor::set_doc_path`
    /// should be used instead
    pub fn set_path(&mut self, path: Option<&Path>) {
        let path = path.map(helix_stdx::path::canonicalize);

        // `take` to remove any prior relative path that may have existed.
        // This will get set in `relative_path()`.
        self.relative_path.take();
        // Same story: invalidate so the next workspace_root() recomputes against the new path.
        self.workspace_root.take();

        // if parent doesn't exist we still want to open the document
        // and error out when document is saved
        self.path = path;

        self.detect_readonly();
        self.pickup_last_saved_time();
    }

    /// Set the programming language for the file and load associated data (e.g. highlighting)
    /// if it exists.
    pub fn set_language(
        &mut self,
        language_config: Option<Arc<syntax::config::LanguageConfiguration>>,
        loader: &syntax::Loader,
    ) {
        self.language = language_config;
        self.syntax_generation += 1;
        self.syntax = self.language.as_ref().and_then(|config| {
            Syntax::new(self.text.slice(..), config.language(), loader)
                .map_err(|err| {
                    // `NoRootConfig` means that there was an issue loading the language/syntax
                    // config for the root language of the document. An error must have already
                    // been logged by `LanguageData::syntax_config`.
                    if err != syntax::HighlighterError::NoRootConfig {
                        log::warn!("Error building syntax for '{}': {err}", self.display_name());
                    }
                })
                .ok()
        });
    }

    /// Set the programming language for the file if you know the language but don't have the
    /// [`syntax::config::LanguageConfiguration`] for it.
    pub fn set_language_by_language_id(
        &mut self,
        language_id: &str,
        loader: &syntax::Loader,
    ) -> anyhow::Result<()> {
        let language = loader
            .language_for_name(language_id)
            .ok_or_else(|| anyhow!("invalid language id: {}", language_id))?;
        let config = loader.language(language).config().clone();
        self.set_language(Some(config), loader);
        Ok(())
    }

    /// Select text within the [`Document`].
    pub fn set_selection(&mut self, view_id: ViewId, selection: Selection) {
        // TODO: use a transaction?
        self.selections
            .insert(view_id, selection.ensure_invariants(self.text().slice(..)));
        self.last_view = Some(view_id);

        if let Some((container, selection)) = self
            .fold_container
            .get_mut(&view_id)
            .zip(self.selections.get(&view_id))
        {
            unfold_selection(container, self.text.slice(..), selection)
        }

        helix_event::dispatch(SelectionDidChange {
            doc: self,
            view: view_id,
        })
    }

    /// Find the origin selection of the text in a document, i.e. where
    /// a single cursor would go if it were on the first grapheme. If
    /// the text is empty, returns (0, 0).
    pub fn origin(&self) -> Range {
        if self.text().len_chars() == 0 {
            return Range::new(0, 0);
        }

        Range::new(0, 1).grapheme_aligned(self.text().slice(..))
    }

    /// Get the line of cursor for the primary selection
    pub fn cursor_line(&self, view_id: ViewId) -> usize {
        let text = self.text();
        let selection = self.selection(view_id);
        text.char_to_line(selection.primary().cursor(text.slice(..)))
    }

    /// Reset the view's selection on this document to the
    /// [origin](Document::origin) cursor.
    pub fn reset_selection(&mut self, view_id: ViewId) {
        let origin = self.origin();
        self.set_selection(view_id, Selection::single(origin.anchor, origin.head));
    }

    /// Initializes a new selection and view_data for the given view
    /// if it does not already have them.
    /// A window new to the document starts where the cursor was last
    /// ([`Document::last_position`]), at the start of the document when it never was anywhere
    /// (or without `remember-cursor-position`).
    pub fn ensure_view_init(&mut self, view_id: ViewId) {
        if !self.selections.contains_key(&view_id) {
            let last = self
                .config
                .load()
                .remember_cursor_position
                .then(|| self.last_position())
                .flatten();
            match last {
                Some((selection, view_position)) => {
                    self.set_selection(view_id, selection);
                    self.view_data_mut(view_id).view_position = view_position;
                }
                None => self.reset_selection(view_id),
            }
        }

        self.view_data_mut(view_id);

        if self.config.load().breadcrumb.enable {
            self.update_breadcrumbs_for_view(view_id);
        }
    }

    /// Mark document as recent used for MRU sorting
    pub fn mark_as_focused(&mut self) {
        self.focused_at = std::time::Instant::now();
    }

    /// Remove a view's selection and inlay hints from this document.
    pub fn remove_view(&mut self, view_id: ViewId) {
        // the cursor was last in this window: where it is goes on being where it was last
        if self.last_view == Some(view_id) {
            self.last_view = None;
            if let Some(selection) = self.selections.get(&view_id) {
                let view_position = self.get_view_offset(view_id).unwrap_or_default();
                self.last_position = Some((selection.clone(), view_position));
            }
        }
        self.selections.remove(&view_id);
        self.view_data.remove(&view_id);
        self.inlay_hints.remove(&view_id);
        self.jump_labels.remove(&view_id);
        self.breadcrumbs.remove(&view_id);
        self.document_highlights.remove(&view_id);
        self.document_highlight_controllers.remove(&view_id);
        self.code_action_hints.remove(&view_id);
        self.code_action_controllers.remove(&view_id);
        // Folds and plugin annotations are per view too; left behind, every later
        // edit keeps updating the folds of windows that no longer exist.
        self.fold_container.remove(&view_id);
        self.plugin_annotations.remove(&view_id);
        self.plugin_panels.remove(&view_id);
        self.plugin_overlays.remove(&view_id);
        self.plugin_line_numbers.remove(&view_id);
    }

    /// Apply a [`Transaction`] to the [`Document`] to change its text.
    /// Moves plugins' annotations, panels, highlights, signs, overlays and line number styles
    /// with the text through `changes` (of `old_text`): an anchor stays with the text after
    /// it, a highlight shrinks to what remains of its text (and goes when nothing does), a
    /// sign or an overlay stays on its line (the line of the start of a deletion when its line
    /// was deleted).
    fn map_plugin_decorations(&mut self, changes: &helix_core::ChangeSet, old_text: &Rope) {
        use helix_core::Assoc;
        for annotations in self.plugin_annotations.values_mut() {
            for annotation in annotations {
                annotation.char_idx = changes.map_pos(annotation.char_idx, Assoc::After);
            }
        }
        for panel in self.plugin_panels.values_mut() {
            panel.char_idx = changes.map_pos(panel.char_idx, Assoc::After);
        }
        if !self.plugin_highlights.is_empty() {
            for highlight in &mut self.plugin_highlights {
                let from = changes.map_pos(highlight.from, Assoc::After);
                let to = changes.map_pos(highlight.to, Assoc::Before);
                highlight.from = from;
                highlight.to = to.max(from);
            }
            self.plugin_highlights.retain(|h| h.from < h.to);
        }
        if !self.plugin_signs.is_empty() {
            let old_lines = old_text.len_lines();
            let new_text = self.text.slice(..);
            for sign in &mut self.plugin_signs {
                let start = old_text.line_to_char(sign.line.min(old_lines.saturating_sub(1)));
                let mapped = changes
                    .map_pos(start, Assoc::After)
                    .min(new_text.len_chars());
                sign.line = new_text.char_to_line(mapped);
            }
            self.plugin_signs.sort_by_key(|sign| sign.line);
        }
        if self
            .plugin_gutters
            .iter()
            .any(|gutter| !gutter.cells.is_empty())
        {
            let old_lines = old_text.len_lines();
            let new_text = self.text.slice(..);
            for gutter in &mut self.plugin_gutters {
                for cell in &mut gutter.cells {
                    let start = old_text.line_to_char(cell.line.min(old_lines.saturating_sub(1)));
                    let mapped = changes
                        .map_pos(start, Assoc::After)
                        .min(new_text.len_chars());
                    cell.line = new_text.char_to_line(mapped);
                }
                gutter.cells.sort_by_key(|cell| cell.line);
            }
        }
        if !self.plugin_overlays.is_empty()
            || !self.plugin_line_numbers.is_empty()
            || !self.plugin_scrollbar_marks.is_empty()
        {
            let old_lines = old_text.len_lines();
            let new_text = self.text.slice(..);
            let map_line = |line: usize| {
                let start = old_text.line_to_char(line.min(old_lines.saturating_sub(1)));
                let mapped = changes
                    .map_pos(start, Assoc::After)
                    .min(new_text.len_chars());
                new_text.char_to_line(mapped)
            };
            for overlays in self.plugin_overlays.values_mut() {
                for overlay in overlays.iter_mut() {
                    overlay.line = map_line(overlay.line);
                }
                overlays.sort_by_key(|overlay| overlay.line);
            }
            for styles in self.plugin_line_numbers.values_mut() {
                for style in styles {
                    style.first = map_line(style.first);
                    style.last = map_line(style.last).max(style.first);
                }
            }
            for mark in &mut self.plugin_scrollbar_marks {
                mark.line = map_line(mark.line);
            }
        }
    }

    fn apply_impl(
        &mut self,
        transaction: &Transaction,
        view_id: ViewId,
        emit_lsp_notification: bool,
    ) -> bool {
        use helix_core::Assoc;

        let changes = transaction.changes();
        if self.locked.is_some() && !changes.is_empty() {
            self.edit_refused = true;
            return false;
        }
        let old_doc = self.text().clone();
        if !changes.apply(&mut self.text) {
            return false;
        }
        if !changes.is_empty() {
            if emit_lsp_notification {
                self.unsent_base = None;
            } else {
                // the servers keep the text from before; back to it (the preview taken back),
                // they are in step again
                let base = self.unsent_base.take().unwrap_or_else(|| old_doc.clone());
                if base.len_chars() != self.text.len_chars() || base != self.text {
                    self.unsent_base = Some(base);
                }
            }
        }
        if let Some(tracked) = self.diff_changes.take() {
            // changes since the diff was worked out, one after the other (lengths that don't
            // line up can't be followed: the diff is then worked out again)
            if tracked.len_after() == changes.len() {
                self.diff_changes = Some(tracked.compose(changes.clone()));
            }
        }

        if changes.is_empty() {
            if let Some(selection) = transaction.selection() {
                self.set_selection(
                    view_id,
                    selection.clone().ensure_invariants(self.text.slice(..)),
                );
            }
            return true;
        }

        self.modified_since_accessed = true;
        self.version += 1;
        // an edit made in a window: the cursor is there
        if self.selections.contains_key(&view_id) {
            self.last_view = Some(view_id);
        }

        for container in self.fold_container.values_mut() {
            container.update_by_transaction(self.text.slice(..), old_doc.slice(..), transaction);
        }

        for (id, selection) in &mut self.selections {
            let ensured_selection = selection
                .clone()
                // Map through changes
                .map(transaction.changes())
                // Ensure all selections across all views still adhere to invariants.
                .ensure_invariants(self.text.slice(..));

            if let Some(container) = self.fold_container.get_mut(id) {
                unfold_selection(container, self.text.slice(..), &ensured_selection);
            }

            *selection = ensured_selection;
        }

        for view_data in self.view_data.values_mut() {
            view_data.view_position.anchor = transaction
                .changes()
                .map_pos(view_data.view_position.anchor, Assoc::Before);
        }

        if let Some((selection, view_position)) = &mut self.last_position {
            *selection = selection
                .clone()
                .map(transaction.changes())
                .ensure_invariants(self.text.slice(..));
            view_position.anchor = transaction
                .changes()
                .map_pos(view_position.anchor, Assoc::Before);
        }

        // generate revert to savepoint
        if !self.savepoints.is_empty() {
            let revert = transaction.invert(&old_doc);
            self.savepoints
                .retain_mut(|save_point| match save_point.upgrade() {
                    Some(savepoint) => {
                        let mut revert_to_savepoint = savepoint.revert.lock();
                        if revert.changes().len_after() != revert_to_savepoint.changes().len() {
                            return true;
                        }
                        *revert_to_savepoint =
                            revert.clone().compose(mem::take(&mut revert_to_savepoint));
                        true
                    }
                    None => false,
                })
        }

        // update tree-sitter syntax tree
        if let Some(syntax) = &mut self.syntax {
            self.syntax_generation += 1;
            let loader = self.syn_loader.load();
            if let Err(err) = syntax.update(
                old_doc.slice(..),
                self.text.slice(..),
                transaction.changes(),
                &loader,
            ) {
                log::error!("TS parser failed, disabling TS for the current buffer: {err}");
                self.syntax = None;
            }
        }

        // TODO: all of that should likely just be hooks
        // start computing the diff in parallel
        if let Some(diff_handle) = &self.diff_handle {
            diff_handle.update_document(self.text.clone(), false);
        }

        // Plugins' decorations follow the text they were put on.
        self.map_plugin_decorations(changes, &old_doc);
        self.changelist.record(changes, self.text.slice(..));

        // map diagnostics over changes too
        changes.update_positions(self.diagnostics.iter_mut().map(|diagnostic| {
            let assoc = if diagnostic.starts_at_word {
                Assoc::BeforeWord
            } else {
                Assoc::After
            };
            (&mut diagnostic.range.start, assoc)
        }));
        changes.update_positions(self.diagnostics.iter_mut().filter_map(|diagnostic| {
            if diagnostic.zero_width {
                // for zero width diagnostics treat the diagnostic as a point
                // rather than a range
                return None;
            }
            let assoc = if diagnostic.ends_at_word {
                Assoc::AfterWord
            } else {
                Assoc::Before
            };
            Some((&mut diagnostic.range.end, assoc))
        }));
        self.diagnostics.retain_mut(|diagnostic| {
            if diagnostic.zero_width {
                diagnostic.range.end = diagnostic.range.start
            } else if diagnostic.range.start >= diagnostic.range.end {
                return false;
            }
            diagnostic.line = self.text.char_to_line(diagnostic.range.start);
            true
        });

        self.diagnostics.sort_by_key(|diagnostic| {
            (
                diagnostic.range,
                diagnostic.severity,
                diagnostic.provider.clone(),
            )
        });

        // Update the inlay hint annotations' positions, helping ensure they are displayed in the proper place
        let apply_inlay_hint_changes = |annotations: &mut Vec<InlineAnnotation>| {
            changes.update_positions(
                annotations
                    .iter_mut()
                    .map(|annotation| (&mut annotation.char_idx, Assoc::After)),
            );
        };

        apply_inlay_hint_changes(&mut self.dap_inline_values);

        self.inlay_hints_oudated = true;
        for text_annotation in self.inlay_hints.values_mut() {
            let DocumentInlayHints {
                id: _,
                type_inlay_hints,
                parameter_inlay_hints,
                other_inlay_hints,
                padding_before_inlay_hints,
                padding_after_inlay_hints,
            } = text_annotation;

            apply_inlay_hint_changes(padding_before_inlay_hints);
            apply_inlay_hint_changes(type_inlay_hints);
            apply_inlay_hint_changes(parameter_inlay_hints);
            apply_inlay_hint_changes(other_inlay_hints);
            apply_inlay_hint_changes(padding_after_inlay_hints);
        }

        for highlights in self.document_highlights.values_mut() {
            let text_len = self.text.len_chars();
            let mut updated = Vec::with_capacity(highlights.ranges.len());
            for mut range in highlights.ranges.drain(..) {
                changes.update_positions(
                    [
                        (&mut range.start, Assoc::After),
                        (&mut range.end, Assoc::After),
                    ]
                    .into_iter(),
                );
                if range.start >= text_len {
                    continue;
                }
                let end = range.end.min(text_len);
                if range.start < end {
                    updated.push(range.start..end);
                }
            }
            highlights.ranges = updated;
        }

        helix_event::dispatch(DocumentDidChange {
            doc: self,
            view: view_id,
            old_text: &old_doc,
            changes,
            ghost_transaction: !emit_lsp_notification,
        });

        // if specified, the current selection should instead be replaced by transaction.selection
        if let Some(selection) = transaction.selection() {
            self.set_selection(
                view_id,
                selection.clone().ensure_invariants(self.text.slice(..)),
            );
        }

        true
    }

    fn apply_inner(
        &mut self,
        transaction: &Transaction,
        view_id: ViewId,
        emit_lsp_notification: bool,
    ) -> bool {
        // store the state just before any changes are made. This allows us to undo to the
        // state just before a transaction was applied.
        if self.changes.is_empty() && !transaction.changes().is_empty() {
            self.old_state = Some(State {
                doc: self.text.clone(),
                selection: self.selection(view_id).clone(),
            });
        }

        let success = self.apply_impl(transaction, view_id, emit_lsp_notification);

        if success && !transaction.changes().is_empty() {
            // Compose this transaction with the previous one.
            // We handle recursion by checking if the existing changes happened
            // BEFORE or AFTER this one.
            take_with(&mut self.changes, |changes| {
                if changes.is_empty() {
                    return transaction.changes().clone();
                }

                // If transaction's after matches changes' before, it's normal sequential.
                if changes.len_after() == transaction.changes().len() {
                    return changes.compose(transaction.changes().clone());
                }

                // If transaction's after matches current changes' before,
                // transaction is L0 -> L1, current is L1 -> L2.
                // It means this transaction happened logically first (recursion).
                if transaction.changes().len_after() == changes.len() {
                    return transaction.changes().clone().compose(changes);
                }

                // Fallback: something is wrong (mismatch), keep current to avoid panic.
                log::warn!("Composition skipped due to unexpected length mismatch: prev_after={}, txn_before={}, txn_after={}, curr_len={}", changes.len_after(), transaction.changes().len(), transaction.changes().len_after(), changes.len());
                changes
            });
        }
        success
    }
    /// Whether the document has changes the language servers weren't told of (the preview of
    /// a completion): positions in it may not exist in their text, so requests made with them
    /// (highlights, signature help, inlay hints) would fail.
    pub fn has_unsent_changes(&self) -> bool {
        self.unsent_base.is_some()
    }

    /// Starts (again) collecting the changes made to this document, from its text now: see
    /// [`Document::diff_changes`].
    pub fn track_diff_changes(&mut self) {
        self.diff_changes = Some(helix_core::ChangeSet::new(self.text.slice(..)));
    }

    /// Stops collecting changes for a diff.
    pub fn untrack_diff_changes(&mut self) {
        self.diff_changes = None;
    }

    /// The changes made since [`Document::track_diff_changes`], all in one; `None` when not
    /// tracked or when they could not be followed.
    pub fn diff_changes(&self) -> Option<&helix_core::ChangeSet> {
        self.diff_changes.as_ref()
    }

    /// Apply a [`Transaction`] to the [`Document`] to change its text.
    pub fn apply(&mut self, transaction: &Transaction, view_id: ViewId) -> bool {
        self.apply_inner(transaction, view_id, true)
    }

    /// Get the line blame for this view
    pub fn line_blame(&self, cursor_line: u32, format: &str) -> Result<String, LineBlameError<'_>> {
        Ok(self.line_blame_data(cursor_line)?.parse_format(format))
    }

    /// The commit that last changed `cursor_line`, with all its details.
    pub fn line_blame_data(
        &self,
        cursor_line: u32,
    ) -> Result<helix_vcs::LineBlame, LineBlameError<'_>> {
        // how many lines were inserted and deleted before the cursor line
        let (inserted_lines, deleted_lines) = self
            .diff_handle()
            .map_or(
                // in theory there can be situations where we don't have the diff for a file
                // but we have the blame. In this case, we can just act like there is no diff
                Some((0, 0)),
                |diff_handle| {
                    // Compute the amount of lines inserted and deleted before the `line`
                    // This information is needed to accurately transform the state of the
                    // file in the file system into what gix::blame knows about (gix::blame only
                    // knows about commit history, it does not know about uncommitted changes)
                    diff_handle
                        .try_load()?
                        .hunks_intersecting_line_ranges(std::iter::once((0, cursor_line as usize)))
                        .try_fold(
                            (0, 0),
                            |(total_inserted_lines, total_deleted_lines), hunk| {
                                // check if the line intersects the hunk's `after` (which represents
                                // inserted lines)
                                (hunk.after.start > cursor_line || hunk.after.end <= cursor_line)
                                    .then_some((
                                        total_inserted_lines + (hunk.after.end - hunk.after.start),
                                        total_deleted_lines + (hunk.before.end - hunk.before.start),
                                    ))
                            },
                        )
                },
            )
            .ok_or(LineBlameError::NotCommittedYet)?;

        let file_blame = match &self.file_blame {
            None => return Err(LineBlameError::NotReadyYet),
            Some(result) => match result {
                Err(err) => {
                    return Err(LineBlameError::NoFileBlame(
                        // convert 0-based line into 1-based line
                        cursor_line.saturating_add(1),
                        err,
                    ));
                }
                Ok(file_blame) => file_blame,
            },
        };

        Ok(file_blame.blame_for_line(cursor_line, inserted_lines, deleted_lines))
    }

    /// Apply a [`Transaction`] to the [`Document`] to change its text
    /// without notifying the language servers. This is useful for temporary transactions
    /// that must not influence the server.
    pub fn apply_temporary(&mut self, transaction: &Transaction, view_id: ViewId) -> bool {
        self.apply_inner(transaction, view_id, false)
    }

    fn undo_redo_impl(&mut self, view: &mut View, undo: bool) -> bool {
        if undo {
            self.append_changes_to_history(view);
        } else if !self.changes.is_empty() {
            return false;
        }
        let mut history = self.history.take();
        let txn = if undo { history.undo() } else { history.redo() };
        let success = if let Some(txn) = txn {
            self.apply_impl(txn, view.id, true)
        } else {
            false
        };
        self.history.set(history);

        if success {
            // reset changeset to fix len
            self.changes = ChangeSet::new(self.text().slice(..));
        }
        success
    }

    /// Undo the last modification to the [`Document`]. Returns whether the undo was successful.
    pub fn undo(&mut self, view: &mut View) -> bool {
        self.undo_redo_impl(view, true)
    }

    /// Redo the last modification to the [`Document`]. Returns whether the redo was successful.
    pub fn redo(&mut self, view: &mut View) -> bool {
        self.undo_redo_impl(view, false)
    }

    /// Creates a reference counted snapshot (called savpepoint) of the document.
    ///
    /// The snapshot will remain valid (and updated) idenfinitly as long as ereferences to it exist.
    /// Restoring the snapshot will restore the selection and the contents of the document to
    /// the state it had when this function was called.
    pub fn savepoint(&mut self, view: &View) -> Arc<SavePoint> {
        let revert = Transaction::new(self.text()).with_selection(self.selection(view.id).clone());
        // check if there is already an existing (identical) savepoint around
        if let Some(savepoint) = self
            .savepoints
            .iter()
            .rev()
            .find_map(|savepoint| savepoint.upgrade())
        {
            let transaction = savepoint.revert.lock();
            if savepoint.view == view.id
                && transaction.changes().is_empty()
                && transaction.selection() == revert.selection()
            {
                drop(transaction);
                return savepoint;
            }
        }
        let savepoint = Arc::new(SavePoint {
            view: view.id,
            revert: Mutex::new(revert),
        });
        self.savepoints.push(Arc::downgrade(&savepoint));
        savepoint
    }

    pub fn restore(&mut self, view: &mut View, savepoint: &SavePoint, emit_lsp_notification: bool) {
        assert_eq!(
            savepoint.view, view.id,
            "Savepoint must not be used with a different view!"
        );
        // search and remove savepoint using a ptr comparison
        // this avoids a deadlock as we need to lock the mutex
        let savepoint_idx = self
            .savepoints
            .iter()
            .position(|savepoint_ref| std::ptr::eq(savepoint_ref.as_ptr(), savepoint))
            .expect("Savepoint must belong to this document");

        let savepoint_ref = self.savepoints.remove(savepoint_idx);
        let mut revert = savepoint.revert.lock();
        self.apply_inner(&revert, view.id, emit_lsp_notification);
        *revert = Transaction::new(self.text()).with_selection(self.selection(view.id).clone());
        self.savepoints.push(savepoint_ref)
    }

    fn earlier_later_impl(&mut self, view: &mut View, uk: UndoKind, earlier: bool) -> bool {
        if earlier {
            self.append_changes_to_history(view);
        } else if !self.changes.is_empty() {
            return false;
        }
        let txns = if earlier {
            self.history.get_mut().earlier(uk)
        } else {
            self.history.get_mut().later(uk)
        };
        let mut success = false;
        for txn in txns {
            if self.apply_impl(&txn, view.id, true) {
                success = true;
            }
        }
        if success {
            // reset changeset to fix len
            self.changes = ChangeSet::new(self.text().slice(..));
        }
        success
    }

    /// Turns the text into that of history revision `revision` (the undo tree), committing
    /// pending changes first. Returns whether the text changed.
    pub fn jump_to_revision(&mut self, view: &mut View, revision: usize) -> bool {
        self.append_changes_to_history(view);
        let txns = self.history.get_mut().jump_to_revision(revision);
        let mut success = false;
        for txn in txns {
            if self.apply_impl(&txn, view.id, true) {
                success = true;
            }
        }
        if success {
            // reset changeset to fix len
            self.changes = ChangeSet::new(self.text().slice(..));
        }
        success
    }

    /// Undo modifications to the [`Document`] according to `uk`.
    pub fn earlier(&mut self, view: &mut View, uk: UndoKind) -> bool {
        self.earlier_later_impl(view, uk, true)
    }

    /// Redo modifications to the [`Document`] according to `uk`.
    pub fn later(&mut self, view: &mut View, uk: UndoKind) -> bool {
        self.earlier_later_impl(view, uk, false)
    }

    /// Commit pending changes to history
    pub fn append_changes_to_history(&mut self, view: &mut View) {
        if self.changes.is_empty() {
            return;
        }

        let new_changeset = ChangeSet::new(self.text().slice(..));
        let changes = std::mem::replace(&mut self.changes, new_changeset);
        // Instead of doing this messy merge we could always commit, and based on transaction
        // annotations either add a new layer or compose into the previous one.
        let transaction =
            Transaction::from(changes).with_selection(self.selection(view.id).clone());

        // HAXX: we need to reconstruct the state as it was before the changes..
        let old_state = self.old_state.take().expect("no old_state available");

        let mut history = self.history.take();
        history.commit_revision(&transaction, &old_state);
        self.history.set(history);
    }

    pub fn id(&self) -> DocumentId {
        self.id
    }

    /// If there are unsaved modifications.
    pub fn is_modified(&self) -> bool {
        let history = self.history.take();
        let current_revision = history.current_revision();
        self.history.set(history);
        log::debug!(
            "id {} modified - last saved: {}, current: {}",
            self.id,
            self.last_saved_revision,
            current_revision
        );
        current_revision != self.last_saved_revision || !self.changes.is_empty()
    }

    /// Save modifications to history, and so [`Self::is_modified`] will return false.
    pub fn reset_modified(&mut self) {
        let history = self.history.take();
        let current_revision = history.current_revision();
        self.history.set(history);
        self.last_saved_revision = current_revision;
    }

    /// Set the document's latest saved revision to the given one.
    pub fn set_last_saved_revision(&mut self, rev: usize, save_time: SystemTime) {
        log::debug!(
            "doc {} revision updated {} -> {}",
            self.id,
            self.last_saved_revision,
            rev
        );
        self.last_saved_revision = rev;
        self.last_saved_time = save_time;
        self.lossy_decode = false;
    }

    /// Get the document's latest saved revision.
    pub fn get_last_saved_revision(&mut self) -> usize {
        self.last_saved_revision
    }

    /// Get the current revision number
    pub fn get_current_revision(&mut self) -> usize {
        self.current_revision()
    }

    pub(crate) fn current_revision(&self) -> usize {
        let history = self.history.take();
        let current_revision = history.current_revision();
        self.history.set(history);
        current_revision
    }

    /// Maps a selection of the text at history revision `revision` to the current text.
    pub fn map_selection_from_revision(&self, selection: &Selection, revision: usize) -> Selection {
        let history = self.history.take();
        let committed = (history.current_revision() != revision)
            .then(|| history.changes_since(revision))
            .flatten();
        self.history.set(history);
        let mut selection = selection.clone();
        if let Some(committed) = committed {
            selection = selection.map(committed.changes());
        }
        selection
            .map(&self.changes)
            .ensure_invariants(self.text.slice(..))
    }

    /// Corresponding language scope name. Usually `source.<lang>`.
    pub fn language_scope(&self) -> Option<&str> {
        self.language
            .as_ref()
            .map(|language| language.scope.as_str())
    }

    /// Language name for the document. Corresponds to the `name` key in
    /// `languages.toml` configuration.
    pub fn language_name(&self) -> Option<&str> {
        self.language
            .as_ref()
            .map(|language| language.language_id.as_str())
    }

    /// Language ID for the document. Either the `language-id`,
    /// or the document language name if no `language-id` has been specified.
    pub fn language_id(&self) -> Option<&str> {
        self.language_config()?
            .language_server_language_id
            .as_deref()
            .or_else(|| self.language_name())
    }

    /// Corresponding [`LanguageConfiguration`].
    pub fn language_config(&self) -> Option<&LanguageConfiguration> {
        self.language.as_deref()
    }

    /// The language configuration of the injection layer at `byte_pos`,
    /// so language-specific behavior follows embedded languages. Falls back to the
    /// document's root language config when there is no syntax tree.
    pub fn language_config_at<'a>(
        &'a self,
        loader: &'a syntax::Loader,
        byte_pos: usize,
    ) -> Option<&'a LanguageConfiguration> {
        match self.syntax() {
            Some(syntax) => {
                let layer = syntax.layer_for_byte_range(byte_pos as u32, byte_pos as u32);
                Some(&**loader.language(syntax.layer(layer).language).config())
            }
            None => self.language_config(),
        }
    }

    /// Current document version, incremented at each change.
    /// The inline completion to show for `view`, if it is still valid: the
    /// document was not edited and the (single) cursor did not move since the
    /// suggestion was requested.
    pub fn inline_completion(
        &self,
        view: ViewId,
    ) -> Option<&crate::inline_completion::InlineCompletion> {
        let selection = self.selections.get(&view)?;
        if selection.len() != 1 {
            return None;
        }
        let cursor = selection.primary().cursor(self.text.slice(..));
        self.inline_completions.current(view, self.version, cursor)
    }

    pub fn version(&self) -> i32 {
        self.version
    }

    pub fn word_completion_enabled(&self) -> bool {
        self.language_config()
            .and_then(|lang_config| lang_config.word_completion.and_then(|c| c.enable))
            .unwrap_or_else(|| self.config.load().word_completion.enable)
    }

    pub fn path_completion_enabled(&self) -> bool {
        self.language_config()
            .and_then(|lang_config| lang_config.path_completion)
            .unwrap_or_else(|| self.config.load().path_completion)
    }

    /// maintains the order as configured in the language_servers TOML array
    pub fn language_servers(&self) -> impl Iterator<Item = &helix_lsp::Client> {
        self.language_config().into_iter().flat_map(move |config| {
            config.language_servers.iter().filter_map(move |features| {
                let ls = &**self.language_servers.get(&features.name)?;
                if ls.is_initialized() {
                    Some(ls)
                } else {
                    None
                }
            })
        })
    }

    pub fn remove_language_server_by_name(&mut self, name: &str) -> Option<Arc<Client>> {
        self.language_servers.remove(name)
    }

    pub fn language_servers_with_feature(
        &self,
        feature: LanguageServerFeature,
    ) -> impl Iterator<Item = &helix_lsp::Client> {
        self.language_config().into_iter().flat_map(move |config| {
            config.language_servers.iter().filter_map(move |features| {
                let ls = &**self.language_servers.get(&features.name)?;
                if ls.is_initialized()
                    && ls.supports_feature(feature)
                    && features.has_feature(feature)
                {
                    Some(ls)
                } else {
                    None
                }
            })
        })
    }

    pub fn supports_language_server(&self, id: LanguageServerId) -> bool {
        self.language_servers().any(|l| l.id() == id)
    }

    pub fn servers_to_load(&self) -> bool {
        self.language_config()
            .map(|lang| !lang.language_servers.is_empty() || lang.debugger.is_some())
            .unwrap_or(false)
    }

    pub fn diff_handle(&self) -> Option<&DiffHandle> {
        self.diff_handle.as_ref()
    }

    /// Intialize/updates the differ for this document with a new base.
    pub fn set_diff_base(&mut self, diff_base: Vec<u8>) {
        if let Ok((diff_base, ..)) = from_reader(&mut diff_base.as_slice(), Some(self.encoding)) {
            if let Some(differ) = &self.diff_handle {
                differ.update_diff_base(diff_base);
                return;
            }
            self.diff_handle = Some(DiffHandle::new(diff_base, self.text.clone()))
        } else {
            self.diff_handle = None;
        }
    }

    pub fn version_control_head(&self) -> Option<Arc<Box<str>>> {
        self.version_control_head.as_ref().map(|a| a.load_full())
    }

    pub fn set_version_control_head(
        &mut self,
        version_control_head: Option<Arc<ArcSwap<Box<str>>>>,
    ) {
        self.version_control_head = version_control_head;
    }

    #[inline]
    /// Tree-sitter AST tree
    /// Replaces the syntax tree (a picker's preview of a file parsed in the background).
    pub fn set_syntax(&mut self, syntax: Option<Syntax>) {
        self.syntax = syntax;
        self.syntax_generation += 1;
    }

    /// A number that changes whenever the syntax tree does: the same number, the same tree.
    pub fn syntax_generation(&self) -> u64 {
        self.syntax_generation
    }

    pub fn syntax(&self) -> Option<&Syntax> {
        self.syntax.as_ref()
    }

    /// The width that the tab character is rendered at
    pub fn tab_width(&self) -> usize {
        self.editor_config
            .tab_width
            .map(|n| n.get() as usize)
            .unwrap_or_else(|| {
                self.language_config()
                    .and_then(|config| config.indent.as_ref())
                    .map_or(DEFAULT_TAB_WIDTH, |config| config.tab_width)
            })
    }

    // The width (in spaces) of a level of indentation.
    pub fn indent_width(&self) -> usize {
        self.indent_style.indent_width(self.tab_width())
    }

    /// Whether the document should have a trailing line ending appended on save.
    pub fn insert_final_newline(&self) -> bool {
        self.editor_config
            .insert_final_newline
            .unwrap_or_else(|| self.config.load().insert_final_newline)
    }

    /// Whether the document should trim whitespace preceding line endings on save.
    pub fn trim_trailing_whitespace(&self) -> bool {
        self.editor_config
            .trim_trailing_whitespace
            .unwrap_or_else(|| self.config.load().trim_trailing_whitespace)
    }

    pub fn changes(&self) -> &ChangeSet {
        &self.changes
    }

    #[inline]
    /// File path on disk.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// File path as a URL.
    pub fn url(&self) -> Option<Url> {
        Url::from_file_path(self.path()?).ok()
    }

    pub fn uri(&self) -> Option<helix_core::Uri> {
        Some(self.path()?.into())
    }

    #[inline]
    pub fn text(&self) -> &Rope {
        &self.text
    }

    #[inline]
    pub fn selection(&self, view_id: ViewId) -> &Selection {
        &self.selections[&view_id]
    }

    #[inline]
    pub fn selections(&self) -> &HashMap<ViewId, Selection> {
        &self.selections
    }

    fn view_data(&self, view_id: ViewId) -> &ViewData {
        self.view_data
            .get(&view_id)
            .expect("This should only be called after ensure_view_init")
    }

    fn view_data_mut(&mut self, view_id: ViewId) -> &mut ViewData {
        self.view_data.entry(view_id).or_default()
    }

    pub(crate) fn get_view_offset(&self, view_id: ViewId) -> Option<ViewPosition> {
        Some(self.view_data.get(&view_id)?.view_position)
    }

    pub fn view_offset(&self, view_id: ViewId) -> ViewPosition {
        self.view_data(view_id).view_position
    }

    /// Where the cursor was last in the document, and the scroll of its window: where it is
    /// in the window it last moved in, or, that window closed, where it was when it closed
    /// (or where [`Document::remember_position`] says). `None` when the document was never
    /// shown.
    pub fn last_position(&self) -> Option<(Selection, ViewPosition)> {
        if let Some(view_id) = self.last_view {
            if let Some(selection) = self.selections.get(&view_id) {
                let view_position = self.get_view_offset(view_id).unwrap_or_default();
                return Some((selection.clone(), view_position));
            }
        }
        self.last_position.clone()
    }

    /// The window the cursor last moved in, while it is open.
    pub fn last_view(&self) -> Option<ViewId> {
        self.last_view
            .filter(|view_id| self.selections.contains_key(view_id))
    }

    /// Notes where the cursor was last (when the file was last closed, say): the next window
    /// to show the document starts there. Ignored when it lies past the end of the text (the
    /// file changed since) or when the cursor has been somewhere in the document already.
    pub fn remember_position(&mut self, selection: Selection, view_position: ViewPosition) {
        let len = self.text.len_chars();
        let fits = view_position.anchor <= len && selection.ranges().iter().all(|r| r.to() <= len);
        if fits && self.last_position().is_none() {
            self.last_position = Some((selection, view_position));
        }
    }

    pub fn set_view_offset(&mut self, view_id: ViewId, new_offset: ViewPosition) {
        self.view_data_mut(view_id).view_position = new_offset;
    }

    pub fn relative_path(&self) -> Option<&Path> {
        self.relative_path
            .get_or_init(|| {
                self.path
                    .as_ref()
                    .map(|path| helix_stdx::path::get_relative_path(path).to_path_buf())
            })
            .as_deref()
    }

    /// The workspace root for this document — the nearest ancestor that contains a `.git`, `.svn`,
    /// `.jj`, or `.helix`. Falls back to the current working directory's workspace when the
    /// document has no path (scratch buffers). Lazily memoised on first call.
    pub fn workspace_root(&self) -> &Path {
        self.workspace_root
            .get_or_init(|| match self.path.as_deref() {
                Some(p) => p
                    .parent()
                    .map(|dir| helix_loader::find_workspace_in(dir).0)
                    .unwrap_or_else(|| helix_loader::find_workspace().0),
                None => helix_loader::find_workspace().0,
            })
    }

    pub fn display_name(&self) -> Cow<'_, str> {
        self.relative_path()
            .map(|path| path.to_string_lossy())
            .or_else(|| self.title.as_deref().map(Cow::Borrowed))
            .unwrap_or_else(|| SCRATCH_BUFFER_NAME.into())
    }

    // transact(Fn) ?

    // -- LSP methods

    #[inline]
    pub fn identifier(&self) -> lsp::TextDocumentIdentifier {
        lsp::TextDocumentIdentifier::new(self.url().unwrap())
    }

    pub fn versioned_identifier(&self) -> lsp::VersionedTextDocumentIdentifier {
        lsp::VersionedTextDocumentIdentifier::new(self.url().unwrap(), self.version)
    }

    pub fn position(
        &self,
        view_id: ViewId,
        offset_encoding: helix_lsp::OffsetEncoding,
    ) -> lsp::Position {
        let text = self.text();

        helix_lsp::util::pos_to_lsp_pos(
            text,
            self.selection(view_id).primary().cursor(text.slice(..)),
            offset_encoding,
        )
    }

    pub fn lsp_diagnostic_to_diagnostic(
        text: &Rope,
        language_config: Option<&LanguageConfiguration>,
        diagnostic: &helix_lsp::lsp::Diagnostic,
        provider: DiagnosticProvider,
        offset_encoding: helix_lsp::OffsetEncoding,
    ) -> Option<Diagnostic> {
        use helix_core::diagnostic::{Range, Severity::*};

        // TODO: convert inside server
        let start =
            if let Some(start) = lsp_pos_to_pos(text, diagnostic.range.start, offset_encoding) {
                start
            } else {
                log::warn!("lsp position out of bounds - {:?}", diagnostic);
                return None;
            };

        let end = if let Some(end) = lsp_pos_to_pos(text, diagnostic.range.end, offset_encoding) {
            end
        } else {
            log::warn!("lsp position out of bounds - {:?}", diagnostic);
            return None;
        };

        let severity = diagnostic.severity.and_then(|severity| match severity {
            lsp::DiagnosticSeverity::ERROR => Some(Error),
            lsp::DiagnosticSeverity::WARNING => Some(Warning),
            lsp::DiagnosticSeverity::INFORMATION => Some(Info),
            lsp::DiagnosticSeverity::HINT => Some(Hint),
            severity => {
                log::error!("unrecognized diagnostic severity: {:?}", severity);
                None
            }
        });

        if let Some(lang_conf) = language_config {
            if let Some(severity) = severity {
                if severity < lang_conf.diagnostic_severity {
                    return None;
                }
            }
        };
        use helix_core::diagnostic::{DiagnosticTag, NumberOrString};

        let code = match diagnostic.code.clone() {
            Some(x) => match x {
                lsp::NumberOrString::Number(x) => Some(NumberOrString::Number(x)),
                lsp::NumberOrString::String(x) => Some(NumberOrString::String(x)),
            },
            None => None,
        };

        let tags = if let Some(tags) = &diagnostic.tags {
            let new_tags = tags
                .iter()
                .filter_map(|tag| match *tag {
                    lsp::DiagnosticTag::DEPRECATED => Some(DiagnosticTag::Deprecated),
                    lsp::DiagnosticTag::UNNECESSARY => Some(DiagnosticTag::Unnecessary),
                    _ => None,
                })
                .collect();

            new_tags
        } else {
            Vec::new()
        };

        let ends_at_word =
            start != end && end != 0 && text.get_char(end - 1).is_some_and(char_is_word);
        let starts_at_word = start != end && text.get_char(start).is_some_and(char_is_word);

        Some(Diagnostic {
            range: Range { start, end },
            ends_at_word,
            starts_at_word,
            zero_width: start == end,
            line: diagnostic.range.start.line as usize,
            message: diagnostic.message.clone(),
            severity,
            code,
            tags,
            source: diagnostic.source.clone(),
            data: diagnostic.data.clone(),
            provider,
        })
    }

    #[inline]
    /// The width of the plugins' gutter columns.
    pub fn plugin_gutters_width(&self) -> usize {
        self.plugin_gutters.iter().map(|gutter| gutter.width).sum()
    }

    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    pub fn replace_diagnostics(
        &mut self,
        diagnostics: impl IntoIterator<Item = Diagnostic>,
        unchanged_sources: &[String],
        provider: Option<&DiagnosticProvider>,
    ) {
        if unchanged_sources.is_empty() {
            if let Some(provider) = provider {
                self.diagnostics
                    .retain(|diagnostic| &diagnostic.provider != provider);
            } else {
                self.diagnostics.clear();
            }
        } else {
            self.diagnostics.retain(|d| {
                if provider.is_some_and(|provider| provider != &d.provider) {
                    return true;
                }

                if let Some(source) = &d.source {
                    unchanged_sources.contains(source)
                } else {
                    false
                }
            });
        }
        self.diagnostics.extend(diagnostics);
        self.diagnostics.sort_by_key(|diagnostic| {
            (
                diagnostic.range,
                diagnostic.severity,
                diagnostic.provider.clone(),
            )
        });
    }

    /// Removes the diagnostics plugins set (`buffer:set_diagnostics`).
    pub fn clear_plugin_diagnostics(&mut self) {
        self.diagnostics.retain(|diagnostic| {
            !matches!(
                diagnostic.provider,
                helix_core::diagnostic::DiagnosticProvider::Plugin { .. }
            )
        });
    }

    /// clears diagnostics for a given language server id if set, otherwise all diagnostics are cleared
    pub fn clear_diagnostics_for_language_server(&mut self, id: LanguageServerId) {
        self.diagnostics
            .retain(|d| d.provider.language_server_id() != Some(id));
    }

    /// Get the document's auto pairs. If the document has a recognized
    /// language config with auto pairs configured, returns that;
    /// otherwise, falls back to the global auto pairs config. If the global
    /// config is false, then ignore language settings.
    pub fn auto_pairs<'a>(
        &'a self,
        editor: &'a Editor,
        loader: &'a syntax::Loader,
        view: &View,
    ) -> Option<&'a AutoPairs> {
        let global_config = (editor.auto_pairs).as_ref();

        // NOTE: If the user specifies the global auto pairs config as false, then
        //       we want to disable it globally regardless of language settings
        #[allow(clippy::question_mark)]
        {
            if global_config.is_none() {
                return None;
            }
        }

        self.syntax
            .as_ref()
            .and_then(|syntax| {
                let selection = self.selection(view.id).primary();
                let (start, end) = selection.into_byte_range(self.text().slice(..));
                let layer = syntax.layer_for_byte_range(start as u32, end as u32);

                let lang_config = loader.language(syntax.layer(layer).language).config();
                lang_config.auto_pairs.as_ref()
            })
            .or(global_config)
    }

    /// The context used to render a snippet into this document, as seen from `view_id`.
    ///
    /// `mode` decides whether a one character range counts as a selection and `clipboard` is the
    /// text `$CLIPBOARD` expands to.
    pub fn snippet_ctx(
        &self,
        view_id: ViewId,
        mode: Mode,
        clipboard: Option<String>,
    ) -> SnippetRenderCtx {
        crate::snippets::variables::render_ctx(self, view_id, mode, clipboard)
    }

    pub fn text_width(&self) -> usize {
        self.editor_config
            .max_line_length
            .map(|n| n.get() as usize)
            .or_else(|| self.language_config().and_then(|config| config.text_width))
            .unwrap_or_else(|| self.config.load().text_width)
    }

    pub fn text_format(&self, mut viewport_width: u16, theme: Option<&Theme>) -> TextFormat {
        let config = self.config.load();
        let text_width = self.text_width();
        let mut soft_wrap_at_text_width = self
            .language_config()
            .and_then(|config| {
                config
                    .soft_wrap
                    .as_ref()
                    .and_then(|soft_wrap| soft_wrap.wrap_at_text_width)
            })
            .or(config.soft_wrap.wrap_at_text_width)
            .unwrap_or(false);
        if soft_wrap_at_text_width {
            // if the viewport is smaller than the specified
            // width then this setting has no effcet
            if text_width >= viewport_width as usize {
                soft_wrap_at_text_width = false;
            } else {
                viewport_width = text_width as u16;
            }
        }
        let config = self.config.load();
        let editor_soft_wrap = &config.soft_wrap;
        let language_soft_wrap = self
            .language
            .as_ref()
            .and_then(|config| config.soft_wrap.as_ref());
        let enable_soft_wrap = language_soft_wrap
            .and_then(|soft_wrap| soft_wrap.enable)
            .or(editor_soft_wrap.enable)
            .unwrap_or(false);
        let max_wrap = language_soft_wrap
            .and_then(|soft_wrap| soft_wrap.max_wrap)
            .or(config.soft_wrap.max_wrap)
            .unwrap_or(20);
        let max_indent_retain = language_soft_wrap
            .and_then(|soft_wrap| soft_wrap.max_indent_retain)
            .or(editor_soft_wrap.max_indent_retain)
            .unwrap_or(40);
        let tab_width = self.tab_width() as u16;
        TextFormat {
            soft_wrap: enable_soft_wrap && viewport_width > 10,
            tab_width,
            max_wrap: max_wrap.min(viewport_width / 4),
            max_indent_retain: max_indent_retain.min(viewport_width * 2 / 5),
            // avoid spinning forever when the window manager
            // sets the size to something tiny
            viewport_width,
            wrap_indicator_highlight: theme
                .and_then(|theme| theme.find_highlight("ui.virtual.wrap")),
            soft_wrap_at_text_width,
        }
    }

    /// Set the inlay hints for this document and `view_id`.
    pub fn set_inlay_hints(&mut self, view_id: ViewId, inlay_hints: DocumentInlayHints) {
        self.inlay_hints.insert(view_id, inlay_hints);
    }

    pub fn set_jump_labels(&mut self, view_id: ViewId, labels: Vec<Overlay>) {
        self.jump_labels.insert(view_id, labels);
    }

    pub fn remove_jump_labels(&mut self, view_id: ViewId) {
        self.jump_labels.remove(&view_id);
    }

    #[inline]
    pub fn set_document_symbols(
        &mut self,
        symbols: Vec<DocumentSymbol>,
        offset_encoding: OffsetEncoding,
    ) {
        self.symbols = Some(DocumentSymbolCache {
            tree: symbols.into_iter().map(ThinDocumentSymbol::from).collect(),
            offset_encoding,
        });
    }

    /// Store a pre-built symbol tree (used by the tree-sitter fallback).
    #[inline]
    pub fn set_symbol_tree(
        &mut self,
        tree: Vec<ThinDocumentSymbol>,
        offset_encoding: OffsetEncoding,
    ) {
        self.symbols = Some(DocumentSymbolCache {
            tree,
            offset_encoding,
        });
    }

    #[inline]
    pub fn clear_document_symbols(&mut self) {
        self.symbols = None;
        self.clear_breadcrumbs();
    }

    #[inline]
    pub fn clear_breadcrumbs(&mut self) {
        self.breadcrumbs.clear();
    }

    // For all non-hotpaths, we use this function to prevent code bloat.
    #[inline(never)]
    pub fn update_breadcrumbs_for_view(&mut self, view_id: ViewId) {
        self.update_breadcrumbs_for_view_inlined(view_id);
    }

    // We want to make sure this is inlined in the hotpath (cursor position change).
    #[inline(always)]
    pub fn update_breadcrumbs_for_view_inlined(&mut self, view_id: ViewId) {
        #[inline(always)]
        const fn in_range(pos: lsp::Position, range: lsp::Range) -> bool {
            // PERF:
            // Line-based filtering is the most effective early exit indicator,
            // so do first, before other evaluations; this should be friendly to
            // the CPU branch predictor.
            if pos.line < range.start.line || pos.line > range.end.line {
                return false;
            }

            // Check if the cursor position is "in" the symbols "depth".
            //
            // In the context of breadcrumbs, this would be the difference between
            // if the cursor is in an impl block or in an impl block and in a
            // function of the impl block (`|` is the cursor):
            //
            // ```rust
            // impl Foo {
            //     f|n bar() {} // In `bar`: impl Foo > bar
            //
            //   | fn baz() {} // Not in `baz`: impl Foo
            //
            //     fn quux() {} | // Not in `quux`: impl Foo
            // }
            // ```
            if pos.line == range.start.line && pos.character < range.start.character {
                return false;
            }
            if pos.line == range.end.line && pos.character > range.end.character {
                return false;
            }

            true
        }

        let Some(symbols) = self.symbols.as_ref() else {
            return;
        };

        // The view may not have been initialized for this document yet.
        if !self.selections.contains_key(&view_id) {
            return;
        }

        let position = self.position(view_id, symbols.offset_encoding);

        let max_depth = self.config.load().breadcrumb.max_depth;

        let breadcrumb = {
            let breadcrumb = self.breadcrumbs.entry(view_id).or_default();
            breadcrumb.clear();
            breadcrumb
        };

        let mut current = symbols.tree.as_slice();

        while let Some(symbol) = current
            .iter()
            .find(|&symbol| in_range(position, symbol.range))
        {
            breadcrumb.push(Crumb::from(symbol));
            match symbol.children.as_deref() {
                Some(children) => current = children,
                _ => break,
            }
        }

        breadcrumb.truncate_depth(max_depth);
    }

    pub fn set_document_highlights(
        &mut self,
        view_id: ViewId,
        ranges: Vec<std::ops::Range<usize>>,
    ) {
        if ranges.is_empty() {
            self.document_highlights.remove(&view_id);
        } else {
            self.document_highlights
                .insert(view_id, DocumentHighlights { ranges });
        }
    }

    pub fn clear_document_highlights(&mut self, view_id: ViewId) {
        self.document_highlights.remove(&view_id);
    }

    pub fn clear_all_document_highlights(&mut self) {
        self.document_highlights.clear();
        self.document_highlight_controllers.clear();
    }

    pub fn document_highlights(&self, view_id: ViewId) -> Option<&[std::ops::Range<usize>]> {
        self.document_highlights
            .get(&view_id)
            .map(|highlights| highlights.ranges.as_slice())
    }

    pub fn document_highlight_controller(&mut self, view_id: ViewId) -> &mut TaskController {
        self.document_highlight_controllers
            .entry(view_id)
            .or_default()
    }

    pub fn set_code_action_hints(&mut self, view_id: ViewId) {
        self.code_action_hints.insert(view_id);
    }

    pub fn clear_code_action_hints(&mut self, view_id: ViewId) {
        self.code_action_hints.remove(&view_id);
    }

    pub fn clear_all_code_action_hints(&mut self) {
        self.code_action_hints.clear();
        self.code_action_controllers.clear();
    }

    pub fn code_action_hints(&self, view_id: ViewId) -> bool {
        self.code_action_hints.contains(&view_id)
    }

    pub fn code_action_controller(&mut self, view_id: ViewId) -> &mut TaskController {
        self.code_action_controllers.entry(view_id).or_default()
    }

    /// Get the inlay hints for this document and `view_id`.
    pub fn inlay_hints(&self, view_id: ViewId) -> Option<&DocumentInlayHints> {
        self.inlay_hints.get(&view_id)
    }

    /// Completely removes all the inlay hints saved for the document, dropping them to free memory
    /// (since it often means inlay hints have been fully deactivated).
    pub fn reset_all_inlay_hints(&mut self) {
        self.inlay_hints = Default::default();
    }

    pub fn has_language_server_with_feature(&self, feature: LanguageServerFeature) -> bool {
        self.language_servers_with_feature(feature).next().is_some()
    }

    pub fn insert_fold_container(&mut self, view_id: ViewId, container: FoldContainer) {
        self.fold_container.insert(view_id, container);
    }

    /// `None` when container is empty.
    pub fn fold_container(&self, view_id: ViewId) -> Option<&FoldContainer> {
        self.fold_container.get(&view_id)
    }

    fn add_folds_impl(
        &mut self,
        view: &View,
        fold_points: Vec<(StartFoldPoint, EndFoldPoint)>,
        replace: bool,
    ) {
        let text = self.text.slice(..);
        let range = self.selection(view.id).primary();
        let container = self.fold_container.entry(view.id).or_default();

        if replace {
            container.replace(text, fold_points);
        } else {
            container.add(text, fold_points);
        }

        let range = container.throw_range_out_of_folds(text, range);
        self.set_selection(view.id, Selection::single(range.anchor, range.head));

        let scrolloff = self.config.load().scrolloff;
        view.ensure_cursor_in_view(self, scrolloff);
    }

    pub fn add_folds(&mut self, view: &View, fold_points: Vec<(StartFoldPoint, EndFoldPoint)>) {
        self.add_folds_impl(view, fold_points, false);
    }

    pub fn replace_folds(&mut self, view: &View, fold_points: Vec<(StartFoldPoint, EndFoldPoint)>) {
        self.add_folds_impl(view, fold_points, true);
    }

    pub fn remove_folds(&mut self, view: &View, start_indices: Vec<usize>) {
        let text = self.text.slice(..);
        let container = self
            .fold_container
            .get_mut(&view.id)
            .expect("Container must be initialized");

        container.remove(text, start_indices);

        let scrolloff = self.config.load().scrolloff;
        view.ensure_cursor_in_view(self, scrolloff);
    }
}

#[derive(Debug, Default)]
pub struct ViewData {
    view_position: ViewPosition,
}

#[derive(Clone, Debug)]
pub enum FormatterError {
    SpawningFailed {
        command: String,
        error: std::io::ErrorKind,
    },
    BrokenStdin,
    WaitForOutputFailed,
    InvalidUtf8Output,
    NonZeroExitStatus(Option<String>),
    Timeout(u64),
}

impl std::error::Error for FormatterError {}

impl Display for FormatterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SpawningFailed { command, error } => {
                write!(f, "Failed to spawn formatter {}: {:?}", command, error)
            }
            Self::BrokenStdin => write!(f, "Could not write to formatter stdin"),
            Self::WaitForOutputFailed => write!(f, "Waiting for formatter output failed"),
            Self::InvalidUtf8Output => write!(f, "Invalid UTF-8 formatter output"),
            Self::NonZeroExitStatus(Some(output)) => write!(f, "Formatter error: {}", output),
            Self::NonZeroExitStatus(None) => {
                write!(f, "Formatter exited with non zero exit status")
            }
            Self::Timeout(seconds) => {
                write!(f, "Formatter timed out after {seconds} seconds")
            }
        }
    }
}

#[cfg(test)]
mod test {
    use arc_swap::ArcSwap;

    use super::*;

    /// A completion previewed (changes not sent to the language servers) leaves the document
    /// out of step with them until it is taken back, or a change is sent.
    #[test]
    fn unsent_changes_are_known() {
        let mut doc = Document::from(
            Rope::from("fmt.\n"),
            None,
            Arc::new(ArcSwap::new(Arc::new(Config::default()))),
            Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
        );
        let view = ViewId::default();
        doc.set_selection(view, Selection::single(4, 4));
        let unsent: bool = doc.has_unsent_changes();
        assert!(!unsent);

        // the preview of `Println`, then of `Printf` instead
        let preview = Transaction::change(doc.text(), [(4, 4, Some("Println".into()))].into_iter());
        doc.apply_temporary(&preview, view);
        assert!(doc.has_unsent_changes());
        let other = Transaction::change(doc.text(), [(4, 11, Some("Printf".into()))].into_iter());
        doc.apply_temporary(&other, view);
        assert!(doc.has_unsent_changes());
        // taken back: in step again
        let back = Transaction::change(doc.text(), [(4, 10, None)].into_iter());
        doc.apply_temporary(&back, view);
        assert_eq!(doc.text(), "fmt.\n");
        assert!(!doc.has_unsent_changes());

        // previewed, then a change sent (the item taken): in step
        doc.apply_temporary(&preview, view);
        assert!(doc.has_unsent_changes());
        let typed = Transaction::change(doc.text(), [(0, 0, Some("x".into()))].into_iter());
        doc.apply(&typed, view);
        assert!(!doc.has_unsent_changes());
    }

    fn doc_with_text(text: &str) -> Document {
        Document::from(
            Rope::from(text),
            None,
            Arc::new(ArcSwap::new(Arc::new(Config::default()))),
            Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
        )
    }

    /// A cursor on the character at `at` (one character selected).
    fn cursor(at: usize) -> Selection {
        Selection::single(at, at + 1)
    }

    /// Four different window ids.
    fn view_ids() -> [ViewId; 4] {
        let mut views = slotmap::SlotMap::<ViewId, ()>::with_key();
        [(); 4].map(|()| views.insert(()))
    }

    /// A window new to a document starts where the cursor was last: in the window it last
    /// moved in, while that one is open, where it was when it closed after.
    #[test]
    fn a_new_window_starts_where_the_cursor_was_last() {
        let mut doc = doc_with_text("one\ntwo\nthree\nfour\n");
        let [first, second, third, _] = view_ids();
        let none: Option<(Selection, ViewPosition)> = doc.last_position();
        assert_eq!(none, None, "never shown");

        doc.ensure_view_init(first);
        let start: Selection = doc.selection(first).clone();
        assert_eq!(
            start,
            Selection::single(0, 1),
            "a new document starts at its start"
        );

        // the cursor moves in the first window: the second starts there
        doc.set_selection(first, cursor(9));
        doc.set_view_offset(
            first,
            ViewPosition {
                anchor: 4,
                ..Default::default()
            },
        );
        doc.ensure_view_init(second);
        assert_eq!(doc.selection(second), &cursor(9));
        let offset: ViewPosition = doc.view_offset(second);
        assert_eq!(offset.anchor, 4_usize);

        // it moves in the second, which then closes: where it was there is where it was last
        doc.set_selection(second, cursor(14));
        let last: Option<ViewId> = doc.last_view();
        assert_eq!(last, Some(second));
        doc.remove_view(second);
        assert_eq!(doc.last_view(), None);
        doc.ensure_view_init(third);
        assert_eq!(doc.selection(third), &cursor(14));
        // the first window keeps its own place
        assert_eq!(doc.selection(first), &cursor(9));
    }

    /// Where the cursor was last, its window closed, moves with the edits made after (made
    /// with no window of the document); an edit made in a window puts the cursor's last place
    /// there.
    #[test]
    fn the_last_position_moves_with_edits() {
        let mut doc = doc_with_text("one\ntwo\nthree\n");
        let [first, second, third, fourth] = view_ids();
        doc.ensure_view_init(first);
        doc.ensure_view_init(second);
        doc.set_selection(second, cursor(8));
        doc.remove_view(second);
        doc.remove_view(first);
        let shown: usize = doc.selections().len();
        assert_eq!(shown, 0_usize, "shown nowhere");

        // a line put before it
        let edit = Transaction::change(doc.text(), [(0, 0, Some("zero\n".into()))].into_iter());
        let applied: bool = doc.apply_impl(&edit, third, true);
        assert!(applied);
        let (selection, _) = doc.last_position().expect("noted when the window closed");
        assert_eq!(selection, cursor(13));
        doc.ensure_view_init(third);
        assert_eq!(doc.selection(third), &cursor(13));

        // an edit made in a window: the cursor was last there, even without moving it
        doc.ensure_view_init(fourth);
        doc.set_selection(third, cursor(0));
        let edit = Transaction::change(doc.text(), [(19, 19, Some("!".into()))].into_iter());
        doc.apply(&edit, fourth);
        let last: Option<ViewId> = doc.last_view();
        assert_eq!(last, Some(fourth));
    }

    /// Without `remember-cursor-position`, a new window starts at the start of the document,
    /// wherever the cursor was in the others.
    #[test]
    fn without_the_setting_a_new_window_starts_at_the_start() {
        let config = Config {
            remember_cursor_position: false,
            ..Config::default()
        };
        let mut doc = Document::from(
            Rope::from("one\ntwo\nthree\n"),
            None,
            Arc::new(ArcSwap::new(Arc::new(config))),
            Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
        );
        let [first, second, ..] = view_ids();
        doc.ensure_view_init(first);
        doc.set_selection(first, cursor(8));
        let last: Option<(Selection, ViewPosition)> = doc.last_position();
        assert_eq!(last.map(|(selection, _)| selection), Some(cursor(8)));

        doc.ensure_view_init(second);
        assert_eq!(doc.selection(second), &Selection::single(0, 1));
        assert_eq!(
            doc.selection(first),
            &cursor(8),
            "the first keeps its place"
        );
    }

    /// A remembered place (the file's, from when it was last closed) is where a new window
    /// starts; one past the end of the text (the file changed since) is not used.
    #[test]
    fn a_remembered_position_is_used_when_it_fits() {
        let [view, ..] = view_ids();
        let position = ViewPosition {
            anchor: 4,
            horizontal_offset: 0,
            vertical_offset: 0,
        };

        let mut doc = doc_with_text("one\ntwo\nthree\n");
        doc.remember_position(cursor(10), position);
        doc.ensure_view_init(view);
        assert_eq!(doc.selection(view), &cursor(10));
        assert_eq!(doc.view_offset(view), position);

        let mut doc = doc_with_text("one\n");
        doc.remember_position(cursor(10), position);
        let ignored: Option<(Selection, ViewPosition)> = doc.last_position();
        assert_eq!(ignored, None);
        doc.ensure_view_init(view);
        assert_eq!(doc.selection(view), &Selection::single(0, 1));
    }

    #[test]
    fn changeset_to_changes_ignore_line_endings() {
        use helix_lsp::{lsp, Client, OffsetEncoding};
        let text = Rope::from("hello\r\nworld");
        let mut doc = Document::from(
            text,
            None,
            Arc::new(ArcSwap::new(Arc::new(Config::default()))),
            Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
        );
        let view = ViewId::default();
        doc.set_selection(view, Selection::single(0, 0));

        let transaction =
            Transaction::change(doc.text(), vec![(5, 7, Some("\n".into()))].into_iter());
        let old_doc = doc.text().clone();
        doc.apply(&transaction, view);
        let changes = Client::changeset_to_changes(
            &old_doc,
            doc.text(),
            transaction.changes(),
            OffsetEncoding::Utf8,
        );

        assert_eq!(doc.text(), "hello\nworld");

        assert_eq!(
            changes,
            &[lsp::TextDocumentContentChangeEvent {
                range: Some(lsp::Range::new(
                    lsp::Position::new(0, 5),
                    lsp::Position::new(1, 0)
                )),
                text: "\n".into(),
                range_length: None,
            }]
        );
    }

    #[test]
    fn changeset_to_changes() {
        use helix_lsp::{lsp, Client, OffsetEncoding};
        let text = Rope::from("hello");
        let mut doc = Document::from(
            text,
            None,
            Arc::new(ArcSwap::new(Arc::new(Config::default()))),
            Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
        );
        let view = ViewId::default();
        doc.set_selection(view, Selection::single(5, 5));

        // insert

        let transaction = Transaction::insert(doc.text(), doc.selection(view), " world".into());
        let old_doc = doc.text().clone();
        doc.apply(&transaction, view);
        let changes = Client::changeset_to_changes(
            &old_doc,
            doc.text(),
            transaction.changes(),
            OffsetEncoding::Utf8,
        );

        assert_eq!(
            changes,
            &[lsp::TextDocumentContentChangeEvent {
                range: Some(lsp::Range::new(
                    lsp::Position::new(0, 5),
                    lsp::Position::new(0, 5)
                )),
                text: " world".into(),
                range_length: None,
            }]
        );

        // delete

        let transaction = transaction.invert(&old_doc);
        let old_doc = doc.text().clone();
        doc.apply(&transaction, view);
        let changes = Client::changeset_to_changes(
            &old_doc,
            doc.text(),
            transaction.changes(),
            OffsetEncoding::Utf8,
        );

        // line: 0-based.
        // col: 0-based, gaps between chars.
        // 0 1 2 3 4 5 6 7 8 9 0 1
        // |h|e|l|l|o| |w|o|r|l|d|
        //           -------------
        // (0, 5)-(0, 11)
        assert_eq!(
            changes,
            &[lsp::TextDocumentContentChangeEvent {
                range: Some(lsp::Range::new(
                    lsp::Position::new(0, 5),
                    lsp::Position::new(0, 11)
                )),
                text: "".into(),
                range_length: None,
            }]
        );

        // replace

        // also tests that changes are layered, positions depend on previous changes.

        doc.set_selection(view, Selection::single(0, 5));
        let transaction = Transaction::change(
            doc.text(),
            vec![(0, 2, Some("aei".into())), (3, 5, Some("ou".into()))].into_iter(),
        );
        // aeilou
        let old_doc = doc.text().clone();
        doc.apply(&transaction, view);
        let changes = Client::changeset_to_changes(
            &old_doc,
            doc.text(),
            transaction.changes(),
            OffsetEncoding::Utf8,
        );

        assert_eq!(
            changes,
            &[
                // 0 1 2 3 4 5
                // |h|e|l|l|o|
                // ----
                //
                // aeillo
                lsp::TextDocumentContentChangeEvent {
                    range: Some(lsp::Range::new(
                        lsp::Position::new(0, 0),
                        lsp::Position::new(0, 2)
                    )),
                    text: "aei".into(),
                    range_length: None,
                },
                // 0 1 2 3 4 5 6
                // |a|e|i|l|l|o|
                //         -----
                //
                // aeilou
                lsp::TextDocumentContentChangeEvent {
                    range: Some(lsp::Range::new(
                        lsp::Position::new(0, 4),
                        lsp::Position::new(0, 6)
                    )),
                    text: "ou".into(),
                    range_length: None,
                }
            ]
        );
    }

    #[test]
    fn test_line_ending() {
        assert_eq!(
            Document::default(
                Arc::new(ArcSwap::new(Arc::new(Config::default()))),
                Arc::new(ArcSwap::from_pointee(syntax::Loader::default()))
            )
            .text()
            .to_string(),
            helix_core::NATIVE_LINE_ENDING.as_str()
        );
    }

    #[test]
    fn detect_encoding_past_first_read() {
        let mut bytes = b"a\n".repeat(BUF_SIZE);
        bytes.extend(b"caf\xe9\n");
        let (rope, encoding, ..) = from_reader(&mut bytes.as_slice(), None).unwrap();
        assert_eq!(encoding, encoding::WINDOWS_1252);
        assert!(rope.to_string().ends_with("café\n"));
    }

    #[test]
    fn forced_encoding_keeps_foreign_bom_as_text() {
        let utf8_bom = "\u{feff}é".as_bytes();
        let (rope, _, has_bom, _) =
            from_reader(&mut &utf8_bom[..], Some(encoding::WINDOWS_1252)).unwrap();
        assert_eq!(rope, "ï»¿Ã©");
        assert!(!has_bom);
    }

    macro_rules! decode {
        ($name:ident, $label:expr, $label_override:expr) => {
            #[test]
            fn $name() {
                let encoding = encoding::Encoding::for_label($label_override.as_bytes()).unwrap();
                let base_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/encoding");
                let path = base_path.join(format!("{}_in.txt", $label));
                let ref_path = base_path.join(format!("{}_in_ref.txt", $label));
                assert!(path.exists());
                assert!(ref_path.exists());

                let mut file = std::fs::File::open(path).unwrap();
                let text = from_reader(&mut file, Some(encoding.into()))
                    .unwrap()
                    .0
                    .to_string();
                let expectation = std::fs::read_to_string(ref_path).unwrap();
                assert_eq!(text[..], expectation[..]);
            }
        };
        ($name:ident, $label:expr) => {
            decode!($name, $label, $label);
        };
    }

    macro_rules! encode {
        ($name:ident, $label:expr, $label_override:expr) => {
            #[test]
            fn $name() {
                let encoding = encoding::Encoding::for_label($label_override.as_bytes()).unwrap();
                let base_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/encoding");
                let path = base_path.join(format!("{}_out.txt", $label));
                let ref_path = base_path.join(format!("{}_out_ref.txt", $label));
                assert!(path.exists());
                assert!(ref_path.exists());

                let text = Rope::from_str(&std::fs::read_to_string(path).unwrap());
                let mut buf: Vec<u8> = Vec::new();
                helix_lsp::block_on(to_writer(&mut buf, (encoding, false), &text)).unwrap();

                let expectation = std::fs::read(ref_path).unwrap();
                assert_eq!(buf, expectation);
            }
        };
        ($name:ident, $label:expr) => {
            encode!($name, $label, $label);
        };
    }

    decode!(big5_decode, "big5");
    encode!(big5_encode, "big5");
    decode!(euc_kr_decode, "euc_kr", "EUC-KR");
    encode!(euc_kr_encode, "euc_kr", "EUC-KR");
    decode!(gb18030_decode, "gb18030");
    encode!(gb18030_encode, "gb18030");
    decode!(iso_2022_jp_decode, "iso_2022_jp", "ISO-2022-JP");
    encode!(iso_2022_jp_encode, "iso_2022_jp", "ISO-2022-JP");
    decode!(jis0208_decode, "jis0208", "EUC-JP");
    encode!(jis0208_encode, "jis0208", "EUC-JP");
    decode!(jis0212_decode, "jis0212", "EUC-JP");
    decode!(shift_jis_decode, "shift_jis");
    encode!(shift_jis_encode, "shift_jis");
}

#[cfg(test)]
mod breadcrumb_tests {
    use super::{Breadcrumbs, Crumb, ThinDocumentSymbol};
    use helix_lsp::lsp;

    fn symbol(name: &str, start: (u32, u32), end: (u32, u32)) -> ThinDocumentSymbol {
        ThinDocumentSymbol {
            name: name.into(),
            kind: lsp::SymbolKind::FUNCTION,
            range: lsp::Range {
                start: lsp::Position {
                    line: start.0,
                    character: start.1,
                },
                end: lsp::Position {
                    line: end.0,
                    character: end.1,
                },
            },
            children: None,
        }
    }

    #[test]
    fn nest_flat_builds_hierarchy_by_containment() {
        // mod a { fn b() { } }  fn c() {}
        let flat = vec![
            symbol("c", (1, 0), (1, 8)),
            symbol("b", (0, 9), (0, 15)),
            symbol("a", (0, 0), (0, 18)),
        ];

        let tree = ThinDocumentSymbol::nest_flat(flat);

        assert_eq!(tree.len(), 2);
        assert_eq!(tree[0].name.as_ref(), "a");
        let children = tree[0].children.as_ref().unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].name.as_ref(), "b");
        assert!(children[0].children.is_none());
        assert_eq!(tree[1].name.as_ref(), "c");
    }

    #[test]
    fn nest_flat_prefers_outer_range_on_tie() {
        // Two symbols starting at the same position: the wider one is the parent.
        let flat = vec![
            symbol("inner", (0, 0), (0, 5)),
            symbol("outer", (0, 0), (0, 9)),
        ];

        let tree = ThinDocumentSymbol::nest_flat(flat);

        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].name.as_ref(), "outer");
        assert_eq!(tree[0].children.as_ref().unwrap()[0].name.as_ref(), "inner");
    }

    #[test]
    fn truncate_depth_keeps_deepest_and_marks_elided() {
        let mut crumbs = Breadcrumbs::default();
        for i in 0..5 {
            crumbs.push(Crumb {
                name: format!("s{i}").into(),
                kind: lsp::SymbolKind::FUNCTION,
            });
        }
        assert!(!crumbs.elided());

        crumbs.truncate_depth(3);

        assert!(crumbs.elided());
        assert_eq!(crumbs.depth(), 3);
        let names: Vec<_> = crumbs.iter().map(|c| &*c.name).collect();
        assert_eq!(names, ["s2", "s3", "s4"]);
    }

    #[test]
    fn truncate_depth_zero_is_unlimited() {
        let mut crumbs = Breadcrumbs::default();
        for i in 0..5 {
            crumbs.push(Crumb {
                name: format!("s{i}").into(),
                kind: lsp::SymbolKind::FUNCTION,
            });
        }

        crumbs.truncate_depth(0);

        assert!(!crumbs.elided());
        assert_eq!(crumbs.depth(), 5);
    }

    #[test]
    fn clear_resets_elided_flag() {
        let mut crumbs = Breadcrumbs::default();
        for i in 0..5 {
            crumbs.push(Crumb {
                name: format!("s{i}").into(),
                kind: lsp::SymbolKind::FUNCTION,
            });
        }
        crumbs.truncate_depth(2);
        assert!(crumbs.elided());

        crumbs.clear();

        assert!(!crumbs.elided());
        assert!(crumbs.is_empty());
    }
}

#[cfg(test)]
mod changelist_tests {
    use super::{Changelist, CHANGELIST_LEN};
    use helix_core::{Rope, Transaction};

    /// Inserts `text` at `at` in `doc`, recording the change.
    fn insert(list: &mut Changelist, doc: &mut Rope, at: usize, text: &str) {
        let transaction = Transaction::insert(doc, &helix_core::Selection::point(at), text.into());
        transaction.apply(doc);
        list.record(transaction.changes(), doc.slice(..));
    }

    #[test]
    fn changes_on_one_line_are_one_place_and_the_list_is_capped() {
        let mut doc = Rope::from("a\nb\n");
        let mut list = Changelist::default();
        insert(&mut list, &mut doc, 0, "x");
        insert(&mut list, &mut doc, 1, "y");
        assert_eq!(list.positions(), &[1_usize]);
        insert(&mut list, &mut doc, 4, "z");
        assert_eq!(list.positions(), &[1_usize, 4]);
        // a line added above moves the places down with their text
        insert(&mut list, &mut doc, 0, "new\n");
        assert_eq!(list.positions(), &[5_usize, 8, 0]);
        assert_eq!(list.generation(), 4_u64);
        // capped: the oldest places go
        for _ in 0..CHANGELIST_LEN + 10 {
            insert(&mut list, &mut doc, 0, "line\n");
        }
        assert_eq!(list.positions().len(), CHANGELIST_LEN);
    }
}

use arc_swap::{access::Map, ArcSwap};
use futures_util::Stream;
use helix_core::{diagnostic::Severity, pos_at_coords, syntax, Range, Selection};
use helix_lsp::{
    lsp::{self, notification::Notification},
    util::lsp_range_to_range,
    LanguageServerId, LspProgressMap,
};
use helix_stdx::path::get_relative_path;
use helix_view::{
    align_view,
    document::{DocumentOpenError, DocumentSavedEventResult},
    editor::{ConfigEvent, EditorEvent},
    events::EditorConfigDidChange,
    graphics::Rect,
    persistence, theme,
    tree::Layout,
    Align, Editor,
};
use serde_json::json;
use tui::backend::Backend;

use crate::{
    args::Args,
    compositor::{Compositor, Event},
    config::Config,
    handlers,
    job::{Job, Jobs},
    keymap::Keymaps,
    ui::{self, overlay::overlaid},
};

use log::{debug, error, info, warn};
use std::{
    collections::HashMap,
    io::{stdin, IsTerminal},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::plugin_events;
use helix_plugin::{EventData, EventType, EventValue, PluginConfig, PluginEvent, PluginManager};

/// The window title `title-format` asks for. Shell commands (`%sh{...}`) are not run: the title
/// is expanded for every frame.
fn window_title(editor: &Editor) -> Result<String, String> {
    use helix_core::command_line::Token;
    use helix_view::expansion;

    let format = &editor.config().title_format;
    if expansion::has_shell_expansion(format) {
        return Err("shell commands (`%sh{...}`) are not supported in the title".to_string());
    }
    expansion::expand(editor, Token::expand(format.as_str()))
        .map(|title| title.into_owned())
        .map_err(|err| err.to_string())
}

#[cfg_attr(windows, allow(unused_imports))]
use anyhow::{Context, Error};

#[cfg(not(windows))]
use {signal_hook::consts::signal, signal_hook_tokio::Signals};
#[cfg(windows)]
type Signals = futures_util::stream::Empty<()>;

#[cfg(all(not(windows), not(feature = "integration")))]
use tui::backend::TerminaBackend;

#[cfg(all(windows, not(feature = "integration")))]
use tui::backend::CrosstermBackend;

#[cfg(feature = "integration")]
use tui::backend::TestBackend;

#[cfg(all(not(windows), not(feature = "integration")))]
type TerminalBackend = TerminaBackend;
#[cfg(all(windows, not(feature = "integration")))]
type TerminalBackend = CrosstermBackend<std::io::Stdout>;
#[cfg(feature = "integration")]
type TerminalBackend = TestBackend;

#[cfg(not(windows))]
type TerminalEvent = termina::Event;
#[cfg(windows)]
type TerminalEvent = crossterm::event::Event;

type Terminal = tui::terminal::Terminal<TerminalBackend>;

pub struct Application {
    pub compositor: Compositor,
    terminal: Terminal,
    /// What gives the terminal to a shell command writes (the backend's `handover_sequence`),
    /// kept as the frames change it (see `TtyHandover`).
    #[cfg(all(unix, not(feature = "integration")))]
    handover_sequence: Option<Arc<std::sync::Mutex<String>>>,
    /// Pointer shape last sent to the terminal.
    pointer_shape: helix_view::editor::PointerShape,
    pub editor: Editor,

    config: Arc<ArcSwap<Config>>,

    signals: Signals,
    jobs: Jobs,
    lsp_progress: LspProgressMap,
    /// What the language server message being handled changes on screen (see [`LspRedraw`]).
    lsp_redraw: LspRedraw,
    /// A frame is on its way for the messages that change only the background (see
    /// [`LspRedraw::Later`]).
    lsp_redraw_later: Arc<std::sync::atomic::AtomicBool>,
    plugin_manager: Arc<PluginManager>,
    /// The language servers each document was last seen attached to, for `lsp_attach`.
    /// Finds the plugin events without a hook of their own (windows, renames, theme...).
    plugin_watch: plugin_events::Watch,
    /// The id of the plugin popup that is shown.
    plugin_popup: Option<u64>,
    /// Where items added to the open plugin pickers go, by picker id.
    plugin_pickers:
        HashMap<u64, crate::ui::picker::Injector<helix_plugin::types::PluginPickerItem, u64>>,
    /// The configured keys, under the plugins' bindings (`helix.keymap`).
    base_keys: HashMap<helix_view::document::Mode, crate::keymap::KeyTrie>,
    /// The version of the plugins' bindings merged into the keys (`None`: merge again).
    /// The version of the plugins' bindings merged into the keys, and the language of the
    /// focused buffer they were merged for (when some are for some languages only).
    applied_keymaps: Option<(u64, Option<String>, Option<helix_view::DocumentId>)>,
    /// Why the last window title could not be expanded (logged once, not for every frame).
    title_error: Option<String>,
    ui_receiver: tokio::sync::mpsc::UnboundedReceiver<crate::plugin_registry::UiRequest>,

    theme_mode: Option<theme::Mode>,
    /// The socket of `hx --remote` (see [`crate::remote`]).
    remote: Option<crate::remote::Server>,
}

/// The next request of `hx --remote`; never, without a socket.
async fn next_remote_or_never(
    remote: &mut Option<crate::remote::Server>,
) -> crate::remote::Incoming {
    match remote {
        Some(server) => match server.requests.recv().await {
            Some(incoming) => incoming,
            None => std::future::pending().await,
        },
        None => std::future::pending().await,
    }
}

#[cfg(feature = "integration")]
fn setup_integration_logging() {
    let level = std::env::var("HELIX_LOG_LEVEL")
        .map(|lvl| lvl.parse().unwrap())
        .unwrap_or(log::LevelFilter::Info);

    crate::logging::init_stdout(level);
}

/// Whether an input event a layer `consumed` needs a new frame. A plain mouse move changes
/// nothing that is drawn (the pointer's shape is sent on its own): no frame for each of the
/// many moves the terminal reports, which panels, pickers and prompts consume.
fn needs_frame(event: &helix_view::input::Event, consumed: bool) -> bool {
    use helix_view::input::{Event, MouseEvent, MouseEventKind};
    let moved = matches!(
        event,
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            ..
        })
    );
    consumed && !moved
}

impl Application {
    pub fn new(
        args: Args,
        config: Config,
        lang_loader: syntax::Loader,
        workspace_trust: helix_loader::workspace_trust::WorkspaceTrust,
    ) -> Result<Self, Error> {
        #[cfg(feature = "integration")]
        setup_integration_logging();

        use helix_view::editor::Action;

        let mut theme_parent_dirs = vec![helix_loader::config_dir()];
        theme_parent_dirs.extend(helix_loader::runtime_dirs().iter().cloned());
        let theme_loader = theme::Loader::new(&theme_parent_dirs);

        #[cfg(all(not(windows), not(feature = "integration")))]
        let backend = TerminaBackend::new((&config.editor).into())
            .context("failed to create terminal backend")?;
        #[cfg(all(windows, not(feature = "integration")))]
        let backend = CrosstermBackend::new(std::io::stdout(), (&config.editor).into());

        #[cfg(feature = "integration")]
        let backend = TestBackend::new(120, 150);

        let theme_mode = backend.get_theme_mode();
        #[cfg(all(not(windows), not(feature = "integration")))]
        let kitty_multi_cursor_support = backend.supports_kitty_multi_cursor();
        #[cfg(any(windows, feature = "integration"))]
        let kitty_multi_cursor_support = false;
        let mut terminal = Terminal::new(backend)?;
        let area = terminal.size();
        let mut compositor = Compositor::new(area);
        let config = Arc::new(ArcSwap::from_pointee(config));
        let handlers = handlers::setup(config.clone());
        let persistence_config = config.load().editor.persistence.clone();
        let old_file_locs = if persistence_config.old_files {
            HashMap::from_iter(
                persistence::read_file_history()
                    .into_iter()
                    .map(|entry| (entry.path.clone(), (entry.view_position, entry.selection))),
            )
        } else {
            HashMap::new()
        };
        let mut editor = Editor::new(
            area,
            Arc::new(theme_loader),
            Arc::new(ArcSwap::from_pointee(lang_loader)),
            Arc::new(Map::new(Arc::clone(&config), |config: &Config| {
                &config.editor
            })),
            handlers,
            workspace_trust,
            old_file_locs,
        );

        editor.kitty_multi_cursor_support = kitty_multi_cursor_support;

        if let Err(err) = editor.reload_snippets() {
            log::error!("Failed to load snippets: {err:#}");
            editor.set_error(format!("Failed to load snippets: {err:#}"));
        }

        // Load cross-session history into registers when enabled.
        if persistence_config.commands {
            editor
                .registers
                .write(':', persistence::read_command_history())
                .unwrap();
        }
        if persistence_config.search {
            editor
                .registers
                .write('/', persistence::read_search_history())
                .unwrap();
        }
        if persistence_config.clipboard {
            editor
                .registers
                .write('"', persistence::read_clipboard_file())
                .unwrap();
        }

        Self::load_configured_theme(&mut editor, &config.load(), &mut terminal, theme_mode);

        let keys = Box::new(Map::new(Arc::clone(&config), |config: &Config| {
            &config.keys
        }));
        let editor_view = Box::new(ui::EditorView::new(Keymaps::new(keys)));
        compositor.push(editor_view);

        let jobs = Jobs::new();
        if persistence_config.old_files {
            let file_trim = persistence_config.old_files_trim;
            jobs.add(
                Job::new(async move {
                    persistence::trim_file_history(file_trim);
                    Ok(())
                })
                .wait_before_exiting(),
            );
        }
        if persistence_config.commands {
            let commands_trim = persistence_config.commands_trim;
            jobs.add(
                Job::new(async move {
                    persistence::trim_command_history(commands_trim);
                    Ok(())
                })
                .wait_before_exiting(),
            );
        }
        if persistence_config.search {
            let search_trim = persistence_config.search_trim;
            jobs.add(
                Job::new(async move {
                    persistence::trim_search_history(search_trim);
                    Ok(())
                })
                .wait_before_exiting(),
            );
        }

        if args.diff {
            let files: Vec<PathBuf> = args.files.keys().cloned().collect();
            let [old, new] = files.as_slice() else {
                anyhow::bail!("--diff takes two files: the old version and the new one");
            };
            crate::commands::diff::diff_files(&mut editor, old, new)?;
        } else if args.load_tutor {
            let path = helix_loader::runtime_file(Path::new("tutor"));
            editor.open(&path, Action::VerticalSplit)?;
            // Unset path to prevent accidentally saving to the original tutor file.
            doc_mut!(editor).set_path(None);
        } else if !args.files.is_empty() {
            let mut files_it = args.files.into_iter().peekable();

            // If the first file is a directory, skip it and open the explorer on it, with the
            // keyboard in the tree (`[editor.explorer] open-on-directory`), or a file picker
            if let Some((first, _)) = files_it.next_if(|(p, _)| p.is_dir()) {
                let explorer = editor
                    .config()
                    .explorer
                    .open_on_directory
                    .then(|| ui::explorer::Explorer::new(&first, &editor));
                match explorer {
                    Some(Ok(explorer)) => {
                        editor.explorer_panel.visible = true;
                        editor.explorer_panel.focused = true;
                        compositor.push(Box::new(explorer));
                    }
                    explorer => {
                        if let Some(Err(err)) = explorer {
                            editor.set_error(format!("Failed to open explorer: {err}"));
                        }
                        let picker = ui::file_picker(&editor, first);
                        compositor.push(Box::new(overlaid(
                            picker,
                            editor.config().fullscreen_overlay,
                        )));
                    }
                }
            }

            // If there are any more files specified, open them
            if files_it.peek().is_some() {
                let mut nr_of_files = 0;
                // the documents given a place to open at (`hx file:LINE`)
                let mut placed = Vec::new();
                for (file, pos) in files_it {
                    nr_of_files += 1;
                    if file.is_dir() {
                        return Err(anyhow::anyhow!(
                            "expected a path to file, but found a directory: {file:?}. (to open a directory pass it as first argument)"
                        ));
                    } else {
                        // If the user passes in either `--vsplit` or
                        // `--hsplit` as a command line argument, all the given
                        // files will be opened according to the selected
                        // option. If neither of those two arguments are passed
                        // in, just load the files normally.
                        let action = match args.split {
                            _ if nr_of_files == 1 => Action::VerticalSplit,
                            Some(Layout::Vertical) => Action::VerticalSplit,
                            Some(Layout::Horizontal) => Action::HorizontalSplit,
                            None => Action::Load,
                        };
                        let old_id = editor.document_id_by_path(&file);
                        let doc_id = match editor.open(&file, action) {
                            // Ignore irregular files during application init.
                            Err(DocumentOpenError::IrregularFile) => {
                                nr_of_files -= 1;
                                continue;
                            }
                            Err(err) => return Err(anyhow::anyhow!(err)),
                            // We can't open more than 1 buffer for 1 file, in this case we already have opened this file previously
                            Ok(doc_id) if old_id == Some(doc_id) => {
                                nr_of_files -= 1;
                                doc_id
                            }
                            Ok(doc_id) => {
                                ui::default_folding(&mut editor);
                                doc_id
                            }
                        };
                        // with Action::Load all documents have the same view
                        // NOTE: this isn't necessarily true anymore. If
                        // `--vsplit` or `--hsplit` are used, the file which is
                        // opened last is focused on.
                        //
                        // Only apply CLI positions when explicitly provided
                        // (`hx file:LINE[:COL]`, `+N`). When absent, any
                        // position restored by [editor.persistence] old-files
                        // inside open() must stand.
                        if let Some(pos) = pos {
                            let view_id = editor.tree.focus;
                            let doc = doc_mut!(editor, &doc_id);
                            let selection = pos
                                .into_iter()
                                .map(|coords| {
                                    Range::point(pos_at_coords(doc.text().slice(..), coords, true))
                                })
                                .collect();
                            doc.set_selection(view_id, selection);
                            placed.push(doc_id);
                        }
                    }
                }

                // if all files were invalid, replace with empty buffer
                if nr_of_files == 0 {
                    editor.new_file(Action::VerticalSplit);
                } else {
                    editor.set_status(format!(
                        "Loaded {} file{}.",
                        nr_of_files,
                        if nr_of_files == 1 { "" } else { "s" } // avoid "Loaded 1 files." grammo
                    ));
                    // align the view to center after all files are loaded, when the file shown
                    // was given a place to open at: one opening where its cursor was last keeps
                    // the scroll it had
                    let (view, doc) = current!(editor);
                    if placed.contains(&doc.id()) {
                        align_view(doc, view, Align::Center);
                    }
                }
            } else {
                editor.new_file(Action::VerticalSplit);
            }
        } else if stdin().is_terminal() || cfg!(feature = "integration") {
            editor.new_file_welcome();
        } else {
            editor
                .new_file_from_stdin(Action::VerticalSplit)
                .unwrap_or_else(|_| editor.new_file_welcome());
        }

        #[cfg(windows)]
        let signals = futures_util::stream::empty();
        #[cfg(not(windows))]
        let signals = Signals::new([
            signal::SIGTSTP,
            signal::SIGCONT,
            signal::SIGUSR1,
            signal::SIGTERM,
            signal::SIGINT,
        ])
        .context("build signal handler")?;

        let plugin_config = Self::plugin_settings(&config.load());
        let plugin_manager =
            PluginManager::new(plugin_config).expect("Failed to create plugin manager");

        let (ui_handler, ui_receiver) = crate::plugin_registry::get_ui_handler();

        // Register registries
        {
            let engine_arc = plugin_manager.engine();
            let mut engine = engine_arc.write();
            engine.set_builtin_command_registry(crate::plugin_registry::get_registry());
            engine.set_ui_handler(ui_handler);
        }

        if plugin_manager.is_enabled() {
            if let Err(e) = plugin_manager.initialize(&mut editor) {
                log::error!("Failed to initialize plugin manager: {}", e);
            } else {
                log::info!("Plugin system initialized");
                // Not over what a plugin (or a permission warning) said while loading.
                if editor.get_status().is_none() {
                    editor.set_status("Plugin system initialized");
                }
            }
        }
        let plugin_manager = Arc::new(plugin_manager);

        // Without plugins nothing would ever take the queued events but the next frame, which
        // throws them away: don't queue them (a path and a string per selection change and key).
        if plugin_manager.is_enabled() {
            plugin_events::register_hooks();
            editor.pre_save_hook = Some(Self::plugin_pre_save_hook(plugin_manager.clone()));
            let commands = plugin_manager.clone();
            editor.command_hook = Some(Box::new(move |editor, name, args| {
                commands.run_hook(
                    editor,
                    PluginEvent::with_fields(
                        EventType::OnCommandPre,
                        vec![("name", name.into()), ("args", args.into())],
                    ),
                )
            }));
            let completions = plugin_manager.clone();
            editor.plugin_completion_hook = Some(Box::new(move |editor, request| {
                // Plugin code that is running already holds the engine: no completions then.
                if completions.engine().try_write().is_none() {
                    return Vec::new();
                }
                completions.complete(editor, request)
            }));
        }

        // Fire OnBufferOpen for already opened documents
        let docs: Vec<_> = editor
            .documents()
            .filter_map(|doc| doc.path().map(|p| (doc.id(), p.to_path_buf())))
            .collect();

        for (doc_id, path) in docs {
            if let Err(e) = plugin_manager.fire_event(
                &mut editor,
                PluginEvent {
                    event_type: EventType::OnBufferOpen,
                    data: EventData::Buffer {
                        document_id: doc_id,
                        path: Some(path),
                    },
                },
            ) {
                log::error!("Failed to fire plugin event for startup doc: {}", e);
            }
        }
        let ready = PluginEvent {
            event_type: EventType::OnReady,
            data: EventData::None,
        };
        if let Err(e) = plugin_manager.fire_event(&mut editor, ready) {
            log::error!("Failed to fire plugin event: {}", e);
        }

        // What exists at startup is no event: plugins had `ready`.
        let plugin_watch = plugin_events::Watch::new(&editor);
        let base_keys = config.load().keys.clone();

        let mut app = Self {
            compositor,
            terminal,
            #[cfg(all(unix, not(feature = "integration")))]
            handover_sequence: None,
            pointer_shape: helix_view::editor::PointerShape::Default,
            editor,
            config,
            signals,
            jobs,
            lsp_progress: LspProgressMap::new(),
            lsp_redraw: LspRedraw::Now,
            lsp_redraw_later: Default::default(),
            plugin_manager,
            plugin_watch,
            base_keys,
            applied_keymaps: Some((0, None, None)),
            plugin_pickers: HashMap::new(),
            plugin_popup: None,
            title_error: None,
            ui_receiver,
            remote: None,
            theme_mode,
        };
        // Bindings plugins set while loading.
        app.apply_plugin_keymaps();

        Ok(app)
    }

    /// Merges the plugins' key bindings over the configured keys when they changed, or when
    /// the focused buffer's language changed and some are for some languages only: the
    /// keymap reads the keys of the config.
    /// The `[plugins]` table of `config`. The integration tests don't load plugins unless a
    /// test asks for them with its own table: the default directories are the user's own
    /// (`~/.config/helix/plugins`), and every test would run with whatever is there (an
    /// auto-save plugin, say), each one loading them again.
    fn plugin_settings(config: &Config) -> PluginConfig {
        if cfg!(feature = "integration") && config.plugins.is_none() {
            PluginConfig {
                enabled: false,
                ..PluginConfig::default()
            }
        } else {
            config.plugin_config()
        }
    }

    /// Puts the `[plugins]` settings of a config read again (`:config-reload`) in place: when
    /// they changed, the plugins are loaded again with them (a plugin's `config` and
    /// permissions, the directories), and their key bindings applied.
    pub fn apply_plugin_settings(
        &mut self,
        settings: PluginConfig,
    ) -> anyhow::Result<helix_plugin::ConfigUpdate> {
        let update = self
            .plugin_manager
            .update_config(&mut self.editor, settings)?;
        if update == helix_plugin::ConfigUpdate::Reloaded {
            self.applied_keymaps = None;
            self.apply_plugin_keymaps();
        }
        Ok(update)
    }

    fn apply_plugin_keymaps(&mut self) {
        let keymaps = &self.editor.plugin_keymaps;
        let language = keymaps
            .has_language_bindings()
            .then(|| {
                let doc = self.editor.tree.get(self.editor.tree.focus).doc;
                self.editor
                    .document(doc)
                    .and_then(|doc| doc.language_name().map(str::to_string))
            })
            .flatten();
        let document = keymaps
            .has_buffer_bindings()
            .then(|| self.editor.tree.get(self.editor.tree.focus).doc);
        let applied = (keymaps.version, language, document);
        if self.applied_keymaps.as_ref() == Some(&applied) {
            return;
        }
        let mut keys = self.base_keys.clone();
        // the bindings for all buffers first: those for the focused buffer's language go over
        // them, and those for the focused buffer over these
        let (general, scoped): (Vec<_>, Vec<_>) = keymaps
            .bindings
            .iter()
            .filter(|binding| binding.applies_to(applied.1.as_deref(), applied.2))
            .partition(|binding| binding.languages.is_none() && binding.document.is_none());
        let (for_buffer, for_language): (Vec<_>, Vec<_>) = scoped
            .into_iter()
            .partition(|binding| binding.document.is_some());
        for binding in general.into_iter().chain(for_language).chain(for_buffer) {
            let command = match binding.command.parse::<crate::commands::MappableCommand>() {
                Ok(crate::commands::MappableCommand::Typable { name, args, doc }) => {
                    crate::commands::MappableCommand::Typable {
                        name,
                        args,
                        doc: binding.description.clone().unwrap_or(doc),
                    }
                }
                Ok(command) => command,
                Err(err) => {
                    log::error!(
                        "Plugin '{}': cannot bind {:?}: {err}",
                        binding.plugin,
                        binding.command
                    );
                    continue;
                }
            };
            if let Some(trie) = keys.get_mut(&binding.mode) {
                trie.bind(
                    &binding.keys,
                    crate::keymap::KeyTrie::MappableCommand(command),
                );
                if let (Some(menu), Some((_, path))) = (&binding.menu, binding.keys.split_last()) {
                    trie.name_menu(path, menu);
                }
            }
        }
        let mut config = (**self.config.load()).clone();
        config.keys = keys;
        self.config.store(Arc::new(config));
        self.applied_keymaps = Some(applied);
    }

    /// Whether plugins are loaded (never in the integration tests).
    pub fn plugins_enabled(&self) -> bool {
        self.plugin_manager.is_enabled()
    }

    /// Runs the plugins' `buffer_pre_save` handlers before [`Editor::save`] writes a document.
    fn plugin_pre_save_hook(plugin_manager: Arc<PluginManager>) -> helix_view::editor::PreSaveHook {
        Box::new(move |editor, document_id| {
            let event = PluginEvent {
                event_type: EventType::OnBufferPreSave,
                data: EventData::Buffer {
                    document_id,
                    path: editor
                        .document(document_id)
                        .and_then(|doc| doc.path().map(PathBuf::from)),
                },
            };
            // Plugin code that is running already (a handler or command that writes) holds the
            // engine and has the editor: running handlers now would hand the editor out twice.
            // They hear of the save with the next frame instead.
            // A handler returning `false` cancels the save.
            let plugin_code_running = plugin_manager.engine().try_write().is_none();
            if plugin_code_running {
                plugin_events::queue(event);
                true
            } else {
                plugin_manager.run_hook(editor, event)
            }
        })
    }

    fn handle_plugin_events(&mut self) {
        if !self.plugin_manager.is_enabled() {
            return;
        }
        let mut events = plugin_events::take();
        events.extend(self.plugin_watch.events(&self.editor));
        for event in events {
            if let Err(e) = self.plugin_manager.fire_event(&mut self.editor, event) {
                log::error!("Failed to fire plugin event: {}", e);
            }
        }
        // the plugins' own events (`helix.emit`)
        self.plugin_manager.fire_custom_events(&mut self.editor);
    }

    /// Runs the handlers of an event now (not before the next frame).
    fn fire_plugin_event_now(&mut self, event: PluginEvent) {
        if !self.plugin_manager.is_enabled() || !event.event_type.is_subscribed() {
            return;
        }
        if let Err(e) = self.plugin_manager.fire_event(&mut self.editor, event) {
            log::error!("Failed to fire plugin event: {}", e);
        }
    }

    async fn render(&mut self) {
        // A shell command had the terminal (see `terminal_handover`): claimed again, and the
        // whole screen drawn, as when the editor is resumed.
        if self.editor.terminal_handover.take_released() {
            if let Err(err) = self.terminal.claim() {
                log::error!("failed to claim the terminal after a shell command: {err}");
            }
            let area = self.terminal.size();
            self.compositor.resize(area);
            self.compositor.full_redraw = true;
        }
        self.handle_plugin_events();
        // (a window opened since the plugins' bar last changed gets it)
        self.editor.sync_window_bars();
        self.apply_plugin_keymaps();

        if self.compositor.full_redraw {
            self.terminal.clear().expect("Cannot clear the terminal");
            self.compositor.full_redraw = false;
        }

        let mut cx = crate::compositor::Context {
            editor: &mut self.editor,
            jobs: &mut self.jobs,
            scroll: None,
            plugin_manager: Some(self.plugin_manager.clone()),
        };
        // What plugin code run before this frame asked of the compositor (a picker...).
        self.compositor.run_deferred(&mut cx);

        helix_event::start_frame();
        cx.editor.needs_redraw = false;
        // Scrolling brings lenses on screen that the server hasn't given a title yet.
        handlers::code_lenses::resolve_visible_code_lenses(cx.editor);

        let area = self
            .terminal
            .autoresize()
            .expect("Unable to determine terminal size");

        // TODO: need to recalculate view tree if necessary

        cx.editor.cell_size = self.terminal.backend().cell_size();
        cx.editor.kitty_graphics = self.terminal.backend().supports_kitty_graphics();
        let surface = self.terminal.current_buffer_mut();

        // A smooth scroll under way draws the view where this frame shows it; the view is
        // put back where the command put it once the frame (and its cursor) is drawn.
        let scroll_frame = cx.editor.begin_scroll_frame();
        self.compositor.render(area, surface, &mut cx);
        // The secondary cursors the terminal draws (kitty's multiple cursors protocol), except
        // where something was drawn over them since the editor drew its views.
        let secondary_cursors = self
            .compositor
            .find::<ui::EditorView>()
            .map(|editor_view| editor_view.terminal_secondary_cursors(surface))
            .unwrap_or_default();
        self.terminal.set_secondary_cursors(secondary_cursors);
        let (pos, kind) = self.compositor.cursor(area, &self.editor);
        self.editor.end_scroll_frame(scroll_frame);
        // reset cursor cache
        self.editor.cursor_cache.reset();

        // The window title (`set-title`), sent with the frame when it changed.
        let title = self.editor.config().set_title.then(|| {
            window_title(&self.editor).unwrap_or_else(|err| {
                if self.title_error.as_ref() != Some(&err) {
                    log::error!("Failed to expand the window title (`title-format`): {err}");
                    self.title_error = Some(err);
                }
                "hx".to_string()
            })
        });
        self.terminal.set_title(title.as_deref());

        let pos = pos.map(|pos| (pos.col as u16, pos.row as u16));
        self.terminal.draw(pos, kind).unwrap();

        // What gives the terminal back depends on the settings (the mouse...): kept current.
        #[cfg(all(unix, not(feature = "integration")))]
        if let Some(sequence) = &self.handover_sequence {
            let current = self.terminal.backend().handover_sequence();
            let mut kept = sequence.lock().unwrap_or_else(|err| err.into_inner());
            if *kept != current {
                *kept = current;
            }
        }

        // What the frame itself told the plugins (a prompt it showed reports that it is open)
        // gets a frame of its own: they would otherwise hear of it, and change what they show
        // (the inline diagnostics hide their panel), only with the next key, and the prompt
        // would be drawn next to what they no longer want shown.
        if self.plugin_manager.is_enabled() && plugin_events::has_pending() {
            helix_event::request_redraw();
        }
    }

    pub async fn event_loop<S>(&mut self, input_stream: &mut S)
    where
        S: Stream<Item = std::io::Result<TerminalEvent>> + Unpin,
    {
        self.render().await;

        loop {
            if !self.event_loop_until_idle(input_stream).await {
                break;
            }
        }
    }

    /// Runs the job callbacks that are waiting, a bounded number of them.
    ///
    /// Input is handled before anything else (the `biased` select of the event loop), so
    /// during a long burst of it (text pasted as keys, a held key over a slow frame, mouse
    /// movement) the callbacks were never run. Their queue filled up, the handlers' tasks
    /// blocked on it (`dispatch_blocking`) and stopped reading their own queues, and every
    /// key then waited on those in turn (`send_blocking`): 10 ms and more per event, with
    /// callbacks dropped. Run before each input event, they can't pile up, and they run in
    /// the order they would with keys typed one at a time: a callback queued before a key
    /// (closing the prompts when a view loses focus, say) doesn't act on what that key opens.
    fn drain_job_callbacks(&mut self) {
        const MAX_PER_EVENT: usize = 64;
        let mut ran = false;
        for _ in 0..MAX_PER_EVENT {
            let Ok(callback) = self.jobs.callbacks.try_recv() else {
                break;
            };
            if let Some(job) = self.jobs.handle_callback(
                &mut self.editor,
                &mut self.compositor,
                Ok(Some(callback)),
            ) {
                self.jobs.add(job);
            }
            ran = true;
        }
        if ran {
            helix_event::request_redraw();
        }
    }

    pub async fn event_loop_until_idle<S>(&mut self, input_stream: &mut S) -> bool
    where
        S: Stream<Item = std::io::Result<TerminalEvent>> + Unpin,
    {
        // for integration tests only: a call without any input (`send_keys("")`, to let a
        // frame pass) is idle once the idle timeout is over, even when nothing else happens:
        // the last call cleared the timer when it reported idle
        #[cfg(feature = "integration")]
        self.editor.reset_idle_timer();
        loop {
            if self.editor.should_close() {
                return false;
            }

            use futures_util::StreamExt;

            // The frames of a smooth scroll do not keep the editor busy: a test sees the
            // scroll on its way once the idle timeout is over.
            #[cfg(feature = "integration")]
            let mut scroll_frame = false;

            tokio::select! {
                biased;

                Some(signal) = self.signals.next() => {
                    if !self.handle_signals(signal).await {
                        return false;
                    };
                }
                Some(event) = input_stream.next() => {
                    // What was handed to the editor before this event came is done first,
                    // as it is when the keys come one at a time.
                    self.drain_job_callbacks();
                    self.handle_terminal_events(event).await;
                }
                Some(callback) = self.jobs.callbacks.recv() => {
                    if let Some(job) = self.jobs.handle_callback(&mut self.editor, &mut self.compositor, Ok(Some(callback))) {
                        self.jobs.add(job);
                    }
                    helix_event::request_redraw();
                }
                Some(msg) = self.jobs.status_messages.recv() => {
                    let severity = match msg.severity{
                        helix_event::status::Severity::Hint => Severity::Hint,
                        helix_event::status::Severity::Info => Severity::Info,
                        helix_event::status::Severity::Warning => Severity::Warning,
                        helix_event::status::Severity::Error => Severity::Error,
                    };
                    // TODO: show multiple status messages at once to avoid clobbering
                    self.editor.status_msg = Some((msg.message, severity));
                    helix_event::request_redraw();
                }
                Some(callback) = self.jobs.wait_futures.next() => {
                    if let Some(job) = self.jobs.handle_callback(&mut self.editor, &mut self.compositor, callback) {
                        self.jobs.add(job);
                    }
                    helix_event::request_redraw();
                }
                Some(request) = self.ui_receiver.recv() => {
                    self.handle_ui_request(request).await;
                    self.render().await;
                }
                incoming = next_remote_or_never(&mut self.remote) => {
                    self.handle_remote(incoming);
                    self.render().await;
                }
                event = self.editor.wait_event() => {
                    #[cfg(feature = "integration")]
                    {
                        scroll_frame = matches!(event, EditorEvent::Redraw)
                            && self.editor.scroll_animation.is_some();
                    }
                    let _idle_handled = self.handle_editor_event(event).await;

                    #[cfg(feature = "integration")]
                    {
                        // Don't report idle while a save is still in flight, or an assertion on the post-save document state (e.g. its path,
                        // set in `handle_document_write`) can run before the `DocumentSavedEvent` is processed. Slow file I/O on Windows
                        // (atomic_save's rename/fsync dance over the still-open temp file) makes this race observable.
                        // Errors produce an event too, so it cannot hang.
                        if _idle_handled
                            && self.editor.write_count == 0
                            && self.editor.pending_quit.is_none()
                            && self.jobs.wait_futures.is_empty()
                            && !crate::commands::shell_jobs_running()
                        {
                            return true;
                        }
                    }
                }
            }

            self.finish_pending_quit();

            // for integration tests only, reset the idle timer after every
            // event to signal when test events are done processing
            #[cfg(feature = "integration")]
            if !scroll_frame {
                self.editor.reset_idle_timer();
            }
        }
    }

    /// Carries out a quit requested together with a save (`:wq`) once the saves are done.
    fn finish_pending_quit(&mut self) {
        let Some(pending) = self.editor.pending_quit else {
            return;
        };
        if !self.jobs.wait_futures.is_empty() || self.editor.write_count > 0 {
            return;
        }
        self.editor.pending_quit = None;
        let mut cx = crate::compositor::Context {
            editor: &mut self.editor,
            jobs: &mut self.jobs,
            scroll: None,
            plugin_manager: Some(self.plugin_manager.clone()),
        };
        if let Err(err) = crate::commands::typed::run_pending_quit(&mut cx, pending) {
            self.editor.set_error(err.to_string());
        }
    }

    pub fn handle_config_events(&mut self, config_event: ConfigEvent) {
        let old_editor_config = self.editor.config();

        match config_event {
            ConfigEvent::Refresh => self.refresh_config(),

            // Since only the Application can make changes to Editor's config,
            // the Editor must send up a new copy of a modified config so that
            // the Application can apply it.
            ConfigEvent::Update(editor_config) => {
                let mut app_config = (*self.config.load().clone()).clone();
                helix_event::dispatch(EditorConfigDidChange {
                    old_config: &app_config.editor,
                    editor: &mut self.editor,
                });
                // Applied: what follows builds on it (unless a newer change is on its way).
                if self.editor.pending_config.as_deref() == Some(&*editor_config) {
                    self.editor.pending_config = None;
                }
                app_config.editor = *editor_config;
                if let Err(err) = self.terminal.reconfigure((&app_config.editor).into()) {
                    self.editor.set_error(err.to_string());
                };
                self.config.store(Arc::new(app_config));
                // `:set editor-config`: the open files follow.
                if old_editor_config.editor_config != self.editor.config().editor_config {
                    self.refresh_editor_configs();
                }
            }
            ConfigEvent::ThemeChanged => {
                let _ = self.terminal.backend_mut().set_background_color(
                    self.editor
                        .theme
                        .try_get_exact("ui.background")
                        .and_then(|style| style.bg),
                );
                return;
            }
        }

        // Update all the relevant members in the editor after updating
        // the configuration.
        self.editor.refresh_config(&old_editor_config);

        // reset view position in case softwrap was enabled/disabled
        let scrolloff = self.editor.config().scrolloff;
        for (view, _) in self.editor.tree.views() {
            let doc = doc_mut!(self.editor, &view.doc);
            view.ensure_cursor_in_view(doc, scrolloff);
        }
    }

    fn refresh_config(&mut self) {
        let mut plugins = None;
        let mut refresh_config = || -> Result<(), Error> {
            let default_config = Config::load_default()
                .map_err(|err| anyhow::anyhow!("Failed to load config: {}", err))?;

            // Apply any change to editor.workspace_trust before reading local language config.
            self.editor
                .workspace_trust
                .set_config((&default_config.editor.workspace_trust).into());

            // Update the syntax language loader before setting the theme. Setting the theme will
            // call `Loader::set_scopes` which must be done before the documents are re-parsed for
            // the sake of locals highlighting.
            let lang_loader = helix_core::config::user_lang_loader(&self.editor.workspace_trust)?;
            self.editor.syn_loader.store(Arc::new(lang_loader));
            Self::load_configured_theme(
                &mut self.editor,
                &default_config,
                &mut self.terminal,
                self.theme_mode,
            );

            // Re-parse any open documents with the new language config.
            let lang_loader = self.editor.syn_loader.load();
            for document in self.editor.documents.values_mut() {
                document.detect_language(&lang_loader);
                let diagnostics = Editor::doc_diagnostics(
                    &self.editor.language_servers,
                    &self.editor.diagnostics,
                    document,
                );
                document.replace_diagnostics(diagnostics, &[], None);
            }

            self.terminal.reconfigure((&default_config.editor).into())?;
            // The plugins' bindings go over the keys read again.
            self.base_keys = default_config.keys.clone();
            self.applied_keymaps = None;
            let plugin_settings = Self::plugin_settings(&default_config);
            // Store new config
            self.config.store(Arc::new(default_config));
            self.apply_plugin_keymaps();
            // Plugins' new settings: they are loaded again with them (what they say while
            // loading, a missing permission say, is not hidden by "Config refreshed").
            self.editor.clear_status();
            plugins = Some(self.apply_plugin_settings(plugin_settings));
            // Re-read the .editorconfig files, applying what changed (once the new config, with
            // its `editor-config`, and the languages, whose indent is the fallback, are in).
            self.refresh_editor_configs();
            // On failure the previous snippets stay active.
            self.editor
                .reload_snippets()
                .map_err(|err| anyhow::anyhow!("Snippets not reloaded: {err:#}"))?;
            Ok(())
        };

        let refreshed = refresh_config();
        use helix_plugin::ConfigUpdate;
        match (refreshed, plugins) {
            (Err(err), _) => self.editor.set_error(err.to_string()),
            (Ok(_), Some(Err(err))) => self
                .editor
                .set_error(format!("Config refreshed, plugins not reloaded: {err}")),
            (Ok(_), Some(Ok(ConfigUpdate::NeedsRestart))) => self
                .editor
                .set_warning("Config refreshed; plugins are switched on or off at the next start"),
            (Ok(_), Some(Ok(ConfigUpdate::Reloaded))) => {
                if self.editor.get_status().is_none() {
                    self.editor
                        .set_status("Config refreshed, plugins reloaded with their settings");
                }
            }
            (Ok(_), _) => self.editor.set_status("Config refreshed"),
        }
    }

    /// Load the theme set in configuration
    fn load_configured_theme(
        editor: &mut Editor,
        config: &Config,
        terminal: &mut Terminal,
        mode: Option<theme::Mode>,
    ) {
        let true_color = terminal.backend().supports_true_color()
            || config.editor.true_color
            || crate::true_color();
        let theme = config
            .theme
            .as_ref()
            .and_then(|theme_config| {
                let theme = theme_config.choose(mode);
                editor
                    .theme_loader
                    .load(theme)
                    .map_err(|e| {
                        log::warn!("failed to load theme `{}` - {}", theme, e);
                        e
                    })
                    .ok()
                    .filter(|theme| {
                        let colors_ok = true_color || theme.is_16_color();
                        if !colors_ok {
                            log::warn!(
                                "loaded theme `{}` but cannot use it because true color \
                                support is not enabled",
                                theme.name()
                            );
                        }
                        colors_ok
                    })
            })
            .unwrap_or_else(|| editor.theme_loader.default_theme(true_color));
        let _ = editor.set_theme(theme);
    }

    #[cfg(windows)]
    // no signal handling available on windows
    pub async fn handle_signals(&mut self, _signal: ()) -> bool {
        true
    }

    #[cfg(not(windows))]
    pub async fn handle_signals(&mut self, signal: i32) -> bool {
        match signal {
            signal::SIGTSTP => {
                self.restore_term().unwrap();

                // SAFETY:
                //
                // - helix must have permissions to send signals to all processes in its signal
                //   group, either by already having the requisite permission, or by having the
                //   user's UID / EUID / SUID match that of the receiving process(es).
                let res = unsafe {
                    // A pid of 0 sends the signal to the entire process group, allowing the user to
                    // regain control of their terminal if the editor was spawned under another process
                    // (e.g. when running `git commit`).
                    //
                    // We have to send SIGSTOP (not SIGTSTP) to the entire process group, because,
                    // as mentioned above, the terminal will get stuck if `helix` was spawned from
                    // an external process and that process waits for `helix` to complete. This may
                    // be an issue with signal-hook-tokio, but the author of signal-hook believes it
                    // could be a tokio issue instead:
                    // https://github.com/vorner/signal-hook/issues/132
                    libc::kill(0, signal::SIGSTOP)
                };

                if res != 0 {
                    let err = std::io::Error::last_os_error();
                    eprintln!("{}", err);
                    let res = err.raw_os_error().unwrap_or(1);
                    std::process::exit(res);
                }
            }
            signal::SIGCONT => {
                // Copy/Paste from same issue from neovim:
                // https://github.com/neovim/neovim/issues/12322
                // https://github.com/neovim/neovim/pull/13084
                for retries in 1..=10 {
                    match self.terminal.claim() {
                        Ok(()) => break,
                        Err(err) if retries == 10 => panic!("Failed to claim terminal: {}", err),
                        Err(_) => continue,
                    }
                }

                // redraw the terminal
                let area = self.terminal.size();
                self.compositor.resize(area);
                self.terminal.clear().expect("couldn't clear terminal");

                self.render().await;
            }
            signal::SIGUSR1 => {
                self.refresh_config();
                self.render().await;
            }
            signal::SIGTERM | signal::SIGINT => {
                self.restore_term().unwrap();
                return false;
            }
            _ => unreachable!(),
        }

        true
    }

    pub async fn handle_idle_timeout(&mut self) {
        // Like Vim's `CursorHold`: run now, a frame may not follow.
        self.fire_plugin_event_now(PluginEvent::with_fields(EventType::OnIdle, Vec::new()));
        let mut cx = crate::compositor::Context {
            editor: &mut self.editor,
            jobs: &mut self.jobs,
            scroll: None,
            plugin_manager: Some(self.plugin_manager.clone()),
        };
        let should_render = self.compositor.handle_event(&Event::IdleTimeout, &mut cx);
        if should_render || self.editor.needs_redraw {
            self.render().await;
        }
    }

    /// Reads the `.editorconfig` files of every open file again, applying what changed.
    fn refresh_editor_configs(&mut self) {
        for doc in self.editor.documents.values_mut() {
            doc.refresh_editor_config();
        }
    }

    /// After `saved` was written: when it is a `.editorconfig` file, reads it again for the
    /// open files under its directory, applying what changed for them.
    fn refresh_editor_config_after_save(&mut self, saved: &Path) {
        if saved.file_name() != Some(std::ffi::OsStr::new(".editorconfig")) {
            return;
        }
        let Some(dir) = saved.parent() else {
            return;
        };
        let mut changed = 0;
        for doc in self.editor.documents.values_mut() {
            if doc.path().is_some_and(|path| path.starts_with(dir)) && doc.refresh_editor_config() {
                changed += 1;
            }
        }
        log::info!("EditorConfig {saved:?} saved: applied to {changed} open file(s)");
    }

    pub fn handle_document_write(&mut self, doc_save_event: DocumentSavedEventResult) {
        let doc_save_event = match doc_save_event {
            Ok(event) => event,
            Err(err) => {
                // Keep the editor (and the unsaved edits) open when a write fails.
                self.editor.pending_quit = None;
                self.editor.set_error(err.to_string());
                let failed = err.downcast_ref::<helix_view::document::DocumentSaveFailed>();
                let event = PluginEvent::with_fields(
                    EventType::OnBufferSaveFailed,
                    vec![
                        (
                            "document_id",
                            failed.map_or(EventValue::Nil, |f| EventValue::Document(f.doc_id)),
                        ),
                        (
                            "path",
                            failed.map(|f| f.path.to_string_lossy().into_owned()).into(),
                        ),
                        ("error", err.to_string().into()),
                    ],
                );
                self.fire_plugin_event_now(event);
                return;
            }
        };

        let doc = match self.editor.document_mut(doc_save_event.doc_id) {
            None => {
                warn!(
                    "received document saved event for non-existent doc id: {}",
                    doc_save_event.doc_id
                );

                return;
            }
            Some(doc) => doc,
        };

        debug!(
            "document {:?} saved with revision {}",
            doc.path(),
            doc_save_event.revision
        );

        doc.set_last_saved_revision(doc_save_event.revision, doc_save_event.save_time);
        // A file saved (under a new name, say) is a recent one.
        let saved_path = doc_save_event.path.clone();
        self.editor.record_recent_file(&saved_path);
        // A `.editorconfig` saved applies to the open files under its directory right away.
        self.refresh_editor_config_after_save(&saved_path);

        let lines = doc_save_event.text.len_lines();
        let size = doc_save_event.text.len_bytes();

        enum Size {
            Bytes(u16),
            HumanReadable(f32, &'static str),
        }

        impl std::fmt::Display for Size {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match self {
                    Self::Bytes(bytes) => write!(f, "{bytes}B"),
                    Self::HumanReadable(size, suffix) => write!(f, "{size:.1}{suffix}"),
                }
            }
        }

        let size = if size < 1024 {
            Size::Bytes(size as u16)
        } else {
            const SUFFIX: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
            let mut size = size as f32;
            let mut i = 0;
            while i < SUFFIX.len() - 1 && size >= 1024.0 {
                size /= 1024.0;
                i += 1;
            }
            Size::HumanReadable(size, SUFFIX[i])
        };

        self.editor
            .set_doc_path(doc_save_event.doc_id, &doc_save_event.path);
        // TODO: fix being overwritten by lsp
        self.editor.set_status(format!(
            "'{}' written, {lines}L {size}",
            get_relative_path(&doc_save_event.path).to_string_lossy(),
        ));
        // after the line above: theirs say more than it
        // the commit message written: the commit
        crate::commands::diff::commit_on_save(
            &mut self.editor,
            &mut self.jobs,
            doc_save_event.doc_id,
        );
        // the result of a merge written: resolved when no conflicts are left
        crate::commands::merge::merge_on_save(
            &mut self.editor,
            &mut self.jobs,
            doc_save_event.doc_id,
        );

        // Fire OnBufferPostSave event
        if let Err(e) = self.plugin_manager.fire_event(
            &mut self.editor,
            PluginEvent {
                event_type: EventType::OnBufferPostSave,
                data: EventData::Buffer {
                    document_id: doc_save_event.doc_id,
                    path: Some(doc_save_event.path.clone()),
                },
            },
        ) {
            log::error!("Failed to fire plugin event: {}", e);
        }
    }

    async fn handle_ui_request(&mut self, request: crate::plugin_registry::UiRequest) {
        use crate::plugin_registry::UiRequest;
        match request {
            UiRequest::OpenPicker {
                picker,
                plugin_name,
                callback_id,
            } => {
                // Dropping the picker (closed with Esc) releases the pending callback.
                let pending = crate::plugin_registry::PendingUiCallback::new(
                    self.plugin_manager.clone(),
                    plugin_name,
                    callback_id,
                );
                let (id, docked) = (picker.id, picker.docked);
                let picker = crate::plugin_registry::plugin_picker(picker, pending);
                // Items added later go through its injector (until it is closed).
                self.plugin_pickers.retain(|_, injector| injector.is_open());
                self.plugin_pickers.insert(id, picker.injector());
                if docked {
                    ui::quickfix::dock(&mut self.compositor, &mut self.editor, picker);
                } else {
                    self.compositor.push(Box::new(overlaid(
                        picker,
                        self.editor.config().fullscreen_overlay,
                    )));
                }
            }
            UiRequest::PickerAdd { picker_id, items } => {
                if let Some(injector) = self.plugin_pickers.get(&picker_id) {
                    let closed = items.into_iter().any(|item| injector.push(item).is_err());
                    if closed {
                        self.plugin_pickers.remove(&picker_id);
                    }
                }
            }
            UiRequest::PickerClose { picker_id } => {
                type PluginPicker = ui::Picker<helix_plugin::types::PluginPickerItem, u64>;
                self.plugin_pickers.remove(&picker_id);
                let overlaid = self
                    .compositor
                    .find_id::<ui::overlay::Overlay<PluginPicker>>(ui::picker::ID)
                    .is_some_and(|overlay| *overlay.content.editor_data() == picker_id);
                if overlaid {
                    self.compositor.remove(ui::picker::ID);
                }
                let docked = self
                    .compositor
                    .find_id::<PluginPicker>(ui::quickfix::ID)
                    .is_some_and(|picker| *picker.editor_data() == picker_id);
                if docked {
                    ui::quickfix::close(&mut self.compositor, &mut self.editor);
                }
            }
            UiRequest::Deliver {
                plugin_name,
                callback_id,
                value,
            } => {
                if let Err(e) = self.plugin_manager.handle_ui_callback(
                    &mut self.editor,
                    plugin_name,
                    callback_id,
                    value,
                ) {
                    log::error!("Plugin callback failed: {e}");
                    self.editor.set_error(format!("Plugin error: {e}"));
                }
            }
            UiRequest::Timer {
                plugin_name,
                timer_id,
            } => {
                if let Err(e) =
                    self.plugin_manager
                        .fire_timer(&mut self.editor, &plugin_name, timer_id)
                {
                    log::error!("{e}");
                    self.editor.set_error(format!("Plugin error: {e}"));
                }
            }
            UiRequest::Popup(popup) => {
                let id = popup.id;
                let area = self.editor.tree.area();
                let component = crate::plugin_registry::plugin_popup(popup, &self.editor, area);
                self.compositor
                    .remove(crate::plugin_registry::PLUGIN_POPUP_ID);
                self.compositor.push(component);
                self.plugin_popup = Some(id);
            }
            UiRequest::PopupClose { popup_id } => {
                let shown = self
                    .compositor
                    .has_id(crate::plugin_registry::PLUGIN_POPUP_ID);
                if shown && self.plugin_popup == Some(popup_id) {
                    self.compositor
                        .remove(crate::plugin_registry::PLUGIN_POPUP_ID);
                }
            }
            UiRequest::Quickfix { open } => {
                if open {
                    // The quicklist, as it is now (not the last list the panel showed).
                    ui::quickfix::close(&mut self.compositor, &mut self.editor);
                    self.compositor.last_quickfix = None;
                    ui::quickfix::reopen(&mut self.compositor, &mut self.editor);
                } else {
                    ui::quickfix::close(&mut self.compositor, &mut self.editor);
                }
            }
            UiRequest::Prompt {
                message,
                default,
                plugin_name,
                callback_id,
            } => {
                // Dropping the prompt (e.g. on abort) releases the pending callback.
                let pending = crate::plugin_registry::PendingUiCallback::new(
                    self.plugin_manager.clone(),
                    plugin_name,
                    callback_id,
                );
                let prompt = crate::ui::Prompt::new(
                    message.into(),
                    None,
                    crate::ui::completers::none,
                    move |cx, input, event| {
                        if event == crate::ui::PromptEvent::Validate {
                            pending.fire(cx.editor, serde_json::Value::String(input.to_string()));
                        }
                    },
                );
                let prompt = if let Some(default) = default {
                    prompt.with_line(default, &self.editor)
                } else {
                    prompt
                };
                self.compositor.push(Box::new(prompt));
            }
            UiRequest::Confirm {
                message,
                plugin_name,
                callback_id,
            } => {
                let pending = crate::plugin_registry::PendingUiCallback::new(
                    self.plugin_manager.clone(),
                    plugin_name,
                    callback_id,
                );
                let prompt = crate::ui::Prompt::new(
                    format!("{} (y/n) ", message).into(),
                    None,
                    crate::ui::completers::none,
                    move |cx, input, event| {
                        if event == crate::ui::PromptEvent::Validate {
                            let confirmed =
                                input.to_lowercase() == "y" || input.to_lowercase() == "yes";
                            pending.fire(cx.editor, serde_json::Value::Bool(confirmed));
                        } else if event == crate::ui::PromptEvent::Abort {
                            pending.fire(cx.editor, serde_json::Value::Bool(false));
                        }
                    },
                );
                self.compositor.push(Box::new(prompt));
            }
            UiRequest::Picker {
                items,
                prompt,
                plugin_name,
                callback_id,
            } => {
                // Dropping the picker (e.g. closed with Esc) releases the pending callback.
                let pending = crate::plugin_registry::PendingUiCallback::new(
                    self.plugin_manager.clone(),
                    plugin_name,
                    callback_id,
                );
                let columns = [ui::PickerColumn::new("item", |item: &String, _data| {
                    item.as_str().into()
                })];
                let picker =
                    crate::ui::Picker::new(columns, 0, items, (), move |cx, item, _action| {
                        pending.fire(cx.editor, serde_json::Value::String(item.clone()));
                    })
                    .with_title("Plugin");
                let picker = if prompt.is_empty() {
                    picker
                } else {
                    picker.with_prompt(prompt)
                };
                self.compositor.push(Box::new(overlaid(
                    picker,
                    self.editor.config().fullscreen_overlay,
                )));
            }
        }
    }

    #[inline(always)]
    pub async fn handle_editor_event(&mut self, event: EditorEvent) -> bool {
        log::debug!("received editor event: {:?}", event);

        match event {
            EditorEvent::DocumentSaved(event) => {
                self.handle_document_write(event);
                self.render().await;
            }
            EditorEvent::ConfigEvent(event) => {
                self.handle_config_events(event);
                self.render().await;
            }
            EditorEvent::LanguageServerMessage((id, call)) => {
                self.lsp_redraw = LspRedraw::Now;
                self.handle_language_server_message(call, id).await;
                match self.lsp_redraw {
                    // (frames are limited to ~30 a second for a flood of messages)
                    LspRedraw::Now => helix_event::request_redraw(),
                    LspRedraw::Later => self.redraw_later(),
                    LspRedraw::Never => (),
                }
            }
            EditorEvent::DebuggerEvent((id, payload)) => {
                let needs_render = self.editor.handle_debugger_message(id, payload).await;
                if needs_render {
                    self.render().await;
                }
            }
            EditorEvent::Redraw => {
                self.render().await;
            }
            EditorEvent::IdleTimer => {
                self.editor.clear_idle_timer();
                self.handle_idle_timeout().await;

                #[cfg(feature = "integration")]
                {
                    return true;
                }
            }
        }

        false
    }

    pub async fn handle_terminal_events(&mut self, event: std::io::Result<TerminalEvent>) {
        #[cfg(not(windows))]
        use termina::escape::csi;

        // A key that ends the keys of a menu (the Space menu...) with a command: a frame
        // without the menu first. A shell command the key runs gets the terminal with the
        // editor's screen on it (see `terminal_handover`), which would still show the menu.
        if let Ok(terminal_event) = &event {
            if self.editor.autoinfo.is_some() && self.ends_a_menu(terminal_event) {
                self.editor.autoinfo = None;
                self.render().await;
            }
        }

        let mut cx = crate::compositor::Context {
            editor: &mut self.editor,
            jobs: &mut self.jobs,
            scroll: None,
            plugin_manager: Some(self.plugin_manager.clone()),
        };
        // Handle key events
        let should_redraw = match event.unwrap() {
            #[cfg(not(windows))]
            termina::Event::WindowResized(termina::WindowSize { rows, cols, .. }) => {
                self.terminal
                    .resize(Rect::new(0, 0, cols, rows))
                    .expect("Unable to resize terminal");

                let area = self.terminal.size();

                self.compositor.resize(area);

                let res = self
                    .compositor
                    .handle_event(&Event::Resize(cols, rows), &mut cx);
                self.plugin_manager
                    .fire_event(
                        &mut self.editor,
                        PluginEvent {
                            event_type: EventType::OnViewChange,
                            data: EventData::None,
                        },
                    )
                    .ok();
                res
            }
            #[cfg(not(windows))]
            // Ignore keyboard release events.
            termina::Event::Key(termina::event::KeyEvent {
                kind: termina::event::KeyEventKind::Release,
                ..
            }) => false,
            #[cfg(not(windows))]
            termina::Event::Csi(csi::Csi::Mode(csi::Mode::ReportTheme(mode))) => {
                let config = self.config.load();
                let mode = mode.into();
                let mode_changed = self.theme_mode.as_ref().is_none_or(|m| m != &mode);
                if mode_changed && config.theme.as_ref().is_some_and(|t| t.is_adaptive()) {
                    self.theme_mode = Some(mode);
                    Self::load_configured_theme(
                        &mut self.editor,
                        &config,
                        &mut self.terminal,
                        self.theme_mode,
                    );
                    true
                } else {
                    false
                }
            }
            #[cfg(windows)]
            TerminalEvent::Resize(width, height) => {
                self.terminal
                    .resize(Rect::new(0, 0, width, height))
                    .expect("Unable to resize terminal");

                let area = self.terminal.size();

                self.compositor.resize(area);

                let res = self
                    .compositor
                    .handle_event(&Event::Resize(width, height), &mut cx);
                self.plugin_manager
                    .fire_event(
                        &mut self.editor,
                        PluginEvent {
                            event_type: EventType::OnViewChange,
                            data: EventData::None,
                        },
                    )
                    .ok();
                res
            }
            #[cfg(windows)]
            // Ignore keyboard release events.
            crossterm::event::Event::Key(crossterm::event::KeyEvent {
                kind: crossterm::event::KeyEventKind::Release,
                ..
            }) => false,
            #[cfg(not(windows))]
            event if event.is_escape() => false,
            event => {
                let event: helix_view::input::Event = event.into();
                // A `key_pre` handler returning `false` drops the key.
                if let helix_view::input::Event::Key(key) = &event {
                    if self.plugin_manager.is_enabled()
                        && EventType::OnKeyPre.is_subscribed()
                        && !self.plugin_manager.run_hook(
                            cx.editor,
                            PluginEvent::with_fields(
                                EventType::OnKeyPre,
                                vec![
                                    ("key", key.to_string().into()),
                                    (
                                        "mode",
                                        format!("{:?}", cx.editor.mode())
                                            .to_ascii_lowercase()
                                            .into(),
                                    ),
                                ],
                            ),
                        )
                    {
                        // (what the handlers did is drawn)
                        if !self.editor.should_close() {
                            self.render().await;
                        }
                        return;
                    }
                }
                if self.plugin_manager.is_enabled() {
                    match &event {
                        helix_view::input::Event::Key(key) => plugin_events::queue(PluginEvent {
                            event_type: EventType::OnKeyPress,
                            data: EventData::KeyPress {
                                key: key.to_string(),
                            },
                        }),
                        helix_view::input::Event::Mouse(mouse) => {
                            if let Some(event) = plugin_events::mouse_event(mouse) {
                                plugin_events::queue(event);
                            }
                        }
                        helix_view::input::Event::Paste(text) => plugin_events::queue_fields(
                            EventType::OnPaste,
                            vec![("text", text.as_str().into())],
                        ),
                        helix_view::input::Event::FocusGained => {
                            plugin_events::queue_fields(EventType::OnFocusGained, Vec::new())
                        }
                        helix_view::input::Event::FocusLost => {
                            plugin_events::queue_fields(EventType::OnFocusLost, Vec::new())
                        }
                        _ => {}
                    }
                }
                if matches!(event, helix_view::input::Event::Mouse(_)) {
                    // Components over a resize handle ask for another shape.
                    cx.editor.pointer_shape = helix_view::editor::PointerShape::Default;
                }
                let consumed = self.compositor.handle_event(&event, &mut cx);
                needs_frame(&event, consumed)
            }
        };

        self.sync_pointer_shape();

        // (a shell command that had the terminal: the frame claims it again)
        let released = self.editor.terminal_handover.is_released();
        if (should_redraw || released) && !self.editor.should_close() {
            self.render().await;
        }
    }

    /// Whether `event` is a key that ends the keys pending in the editor view with a command
    /// (see `Keymaps::ends_with_command`).
    fn ends_a_menu(&mut self, event: &TerminalEvent) -> bool {
        #[cfg(not(windows))]
        if let termina::Event::Key(termina::event::KeyEvent {
            kind: termina::event::KeyEventKind::Release,
            ..
        }) = event
        {
            return false;
        }
        #[cfg(windows)]
        if let crossterm::event::Event::Key(crossterm::event::KeyEvent {
            kind: crossterm::event::KeyEventKind::Release,
            ..
        }) = event
        {
            return false;
        }
        let helix_view::input::Event::Key(key) = helix_view::input::Event::from(event.clone())
        else {
            return false;
        };
        let mode = self.editor.mode();
        self.compositor
            .find::<ui::EditorView>()
            .is_some_and(|view| view.keymaps.ends_with_command(mode, key))
    }

    /// Tells the terminal about the pointer shape the last mouse event asked
    /// for, once per change.
    fn sync_pointer_shape(&mut self) {
        let shape = self.editor.pointer_shape;
        if shape == self.pointer_shape {
            return;
        }
        self.pointer_shape = shape;
        let backend = self.terminal.backend_mut();
        if backend.set_pointer_shape(shape.name()).is_ok() {
            let _ = backend.flush();
        }
    }

    /// A frame in [`LspRedraw::LATER`], for all the messages that come meanwhile.
    fn redraw_later(&self) {
        use std::sync::atomic::Ordering;
        if self.lsp_redraw_later.swap(true, Ordering::AcqRel) {
            return;
        }
        let pending = Arc::clone(&self.lsp_redraw_later);
        let redraw = helix_event::redraw_requester();
        tokio::spawn(async move {
            tokio::time::sleep(LspRedraw::LATER).await;
            pending.store(false, Ordering::Release);
            redraw();
        });
    }

    /// What the last language server message handled changes on screen.
    #[cfg(feature = "integration")]
    pub fn lsp_redraw(&self) -> LspRedraw {
        self.lsp_redraw
    }

    pub async fn handle_language_server_message(
        &mut self,
        call: helix_lsp::Call,
        server_id: LanguageServerId,
    ) {
        use helix_lsp::{Call, MethodCall, Notification};

        macro_rules! language_server {
            () => {
                match self.editor.language_server_by_id(server_id) {
                    Some(language_server) => language_server,
                    None => {
                        warn!("can't find language server with id `{}`", server_id);
                        return;
                    }
                }
            };
        }

        match call {
            Call::Notification(helix_lsp::jsonrpc::Notification { method, params, .. }) => {
                let notification = match Notification::parse(&method, params) {
                    Ok(notification) => notification,
                    Err(helix_lsp::Error::Unhandled) => {
                        info!("Ignoring Unhandled notification from Language Server");
                        self.lsp_redraw = LspRedraw::Never;
                        return;
                    }
                    Err(err) => {
                        error!(
                            "Ignoring unknown notification from Language Server: {}",
                            err
                        );
                        self.lsp_redraw = LspRedraw::Never;
                        return;
                    }
                };

                match notification {
                    Notification::Initialized => {
                        let language_server = language_server!();

                        // Trigger a workspace/didChangeConfiguration notification after initialization.
                        // This might not be required by the spec but Neovim does this as well, so it's
                        // probably a good idea for compatibility.
                        if let Some(config) = language_server.config() {
                            language_server.did_change_configuration(config.clone());
                        }

                        helix_event::dispatch(helix_view::events::LanguageServerInitialized {
                            editor: &mut self.editor,
                            server_id,
                        });
                    }
                    Notification::PublishDiagnostics(params) => {
                        let uri = match helix_core::Uri::try_from(params.uri) {
                            Ok(uri) => uri,
                            Err(err) => {
                                log::error!("{err}");
                                return;
                            }
                        };
                        let language_server = language_server!();
                        if !language_server.is_initialized() {
                            log::error!("Discarding publishDiagnostic notification sent by an uninitialized server: {}", language_server.name());
                            return;
                        }
                        let provider = helix_core::diagnostic::DiagnosticProvider::Lsp {
                            server_id,
                            identifier: None,
                        };
                        // The diagnostics of a file not in a window (rust-analyzer sends them
                        // for the whole workspace) only change counts and pickers.
                        if !self.shown_in_a_window(&uri) {
                            self.lsp_redraw = LspRedraw::Later;
                        }
                        self.editor.handle_lsp_diagnostics(
                            &provider,
                            uri,
                            params.version,
                            params.diagnostics,
                        );
                    }
                    Notification::ShowMessage(params) => {
                        self.handle_show_message(params.typ, params.message);
                    }
                    Notification::LogMessage(params) => {
                        log::debug!("window/logMessage: {:?}", params);
                        // only logged, unless shown below
                        self.lsp_redraw = LspRedraw::Never;

                        // Also show as notification if enabled
                        if self.config.load().editor.lsp.display_messages {
                            match params.typ {
                                lsp::MessageType::ERROR => {
                                    self.editor.notify_error(params.message);
                                    self.lsp_redraw = LspRedraw::Now;
                                }
                                lsp::MessageType::WARNING => {
                                    self.editor.notify_warning(params.message);
                                    self.lsp_redraw = LspRedraw::Now;
                                }
                                // Skip info messages to reduce noise from background operations
                                _ => {}
                            };
                        }
                    }
                    Notification::ProgressMessage(params)
                        if !self
                            .compositor
                            .has_component(std::any::type_name::<ui::Prompt>()) =>
                    {
                        let editor_view = self
                            .compositor
                            .find::<ui::EditorView>()
                            .expect("expected at least one EditorView");
                        let lsp::ProgressParams {
                            token,
                            value: lsp::ProgressParamsValue::WorkDone(work),
                        } = params;
                        let (title, message, percentage) = match &work {
                            lsp::WorkDoneProgress::Begin(lsp::WorkDoneProgressBegin {
                                title,
                                message,
                                percentage,
                                ..
                            }) => (Some(title), message, percentage),
                            lsp::WorkDoneProgress::Report(lsp::WorkDoneProgressReport {
                                message,
                                percentage,
                                ..
                            }) => {
                                // How far the work is: the spinner turns and the message (if
                                // shown) changes, a few times a second at most, not with every
                                // report (an indexing server sends hundreds).
                                self.lsp_redraw = LspRedraw::Later;
                                (None, message, percentage)
                            }
                            lsp::WorkDoneProgress::End(lsp::WorkDoneProgressEnd { message }) => {
                                if message.is_some() {
                                    (None, message, &None)
                                } else {
                                    self.lsp_progress.end_progress(server_id, &token);
                                    if !self.lsp_progress.is_progressing(server_id) {
                                        editor_view.spinners_mut().get_or_create(server_id).stop();
                                        handlers::diagnostics::request_all_document_diagnostics_for_language_server(
                                            &mut self.editor,
                                            server_id,
                                        );
                                    }
                                    self.editor.clear_status();

                                    // we want to render to clear any leftover spinners or messages
                                    return;
                                }
                            }
                        };

                        if self.editor.config().lsp.display_progress_messages {
                            let title =
                                title.or_else(|| self.lsp_progress.title(server_id, &token));
                            if title.is_some() || percentage.is_some() || message.is_some() {
                                use std::fmt::Write as _;
                                let mut status = format!("{}: ", language_server!().name());
                                if let Some(percentage) = percentage {
                                    write!(status, "{percentage:>2}% ").unwrap();
                                }
                                if let Some(title) = title {
                                    status.push_str(title);
                                }
                                if title.is_some() && message.is_some() {
                                    status.push_str(" ⋅ ");
                                }
                                if let Some(message) = message {
                                    status.push_str(message);
                                }
                                self.editor.set_status(status);
                            }
                        }

                        match work {
                            lsp::WorkDoneProgress::Begin(begin_status) => {
                                self.lsp_progress
                                    .begin(server_id, token.clone(), begin_status);
                            }
                            lsp::WorkDoneProgress::Report(report_status) => {
                                self.lsp_progress
                                    .update(server_id, token.clone(), report_status);
                            }
                            lsp::WorkDoneProgress::End(_) => {
                                self.lsp_progress.end_progress(server_id, &token);
                                if !self.lsp_progress.is_progressing(server_id) {
                                    editor_view.spinners_mut().get_or_create(server_id).stop();
                                    handlers::diagnostics::request_all_document_diagnostics_for_language_server(
                                        &mut self.editor,
                                        server_id,
                                    );
                                };
                            }
                        }
                    }
                    Notification::ProgressMessage(_params) => {
                        // do nothing
                        self.lsp_redraw = LspRedraw::Never;
                    }
                    Notification::Exit => {
                        let status =
                            format!("Language server exited: {}", language_server!().name());
                        self.editor.set_status(status);

                        // LSPs may produce diagnostics for files that haven't been opened in helix,
                        // we need to clear those and remove the entries from the list if this leads to
                        // an empty diagnostic list for said files
                        for diags in self.editor.diagnostics.values_mut() {
                            diags.retain(|(_, provider)| {
                                provider.language_server_id() != Some(server_id)
                            });
                        }

                        self.editor.diagnostics.retain(|_, diags| !diags.is_empty());

                        // Clear any diagnostics for documents with this server open.
                        for doc in self.editor.documents_mut() {
                            doc.clear_diagnostics_for_language_server(server_id);
                        }

                        helix_event::dispatch(helix_view::events::LanguageServerExited {
                            editor: &mut self.editor,
                            server_id,
                        });

                        // Remove the language server from the registry.
                        self.editor.language_servers.remove_by_id(server_id);
                    }
                }
            }
            Call::MethodCall(helix_lsp::jsonrpc::MethodCall {
                method, params, id, ..
            }) => {
                let reply = match MethodCall::parse(&method, params) {
                    Err(helix_lsp::Error::Unhandled) => {
                        error!(
                            "Language Server: Method {} not found in request {}",
                            method, id
                        );
                        Err(helix_lsp::jsonrpc::Error {
                            code: helix_lsp::jsonrpc::ErrorCode::MethodNotFound,
                            message: format!("Method not found: {}", method),
                            data: None,
                        })
                    }
                    Err(err) => {
                        log::error!(
                            "Language Server: Received malformed method call {} in request {}: {}",
                            method,
                            id,
                            err
                        );
                        Err(helix_lsp::jsonrpc::Error {
                            code: helix_lsp::jsonrpc::ErrorCode::ParseError,
                            message: format!("Malformed method call: {}", method),
                            data: None,
                        })
                    }
                    Ok(MethodCall::WorkDoneProgressCreate(params)) => {
                        self.lsp_progress.create(server_id, params.token);

                        let editor_view = self
                            .compositor
                            .find::<ui::EditorView>()
                            .expect("expected at least one EditorView");
                        let spinner = editor_view.spinners_mut().get_or_create(server_id);
                        if spinner.is_stopped() {
                            spinner.start();
                        }

                        Ok(serde_json::Value::Null)
                    }
                    Ok(MethodCall::ApplyWorkspaceEdit(params)) => {
                        let language_server = language_server!();
                        if language_server.is_initialized() {
                            let offset_encoding = language_server.offset_encoding();
                            // The savepoints of a previewed completion would later undo the edit
                            // without telling the server.
                            if let Some(editor_view) = self.compositor.find::<ui::EditorView>() {
                                editor_view.clear_completion(&mut self.editor);
                            }
                            let res = self
                                .editor
                                .apply_workspace_edit(offset_encoding, &params.edit);

                            Ok(json!(lsp::ApplyWorkspaceEditResponse {
                                applied: res.is_ok(),
                                failure_reason: res.as_ref().err().map(|err| err.kind.to_string()),
                                failed_change: res
                                    .as_ref()
                                    .err()
                                    .map(|err| err.failed_change_idx as u32),
                            }))
                        } else {
                            Err(helix_lsp::jsonrpc::Error {
                                code: helix_lsp::jsonrpc::ErrorCode::InvalidRequest,
                                message: "Server must be initialized to request workspace edits"
                                    .to_string(),
                                data: None,
                            })
                        }
                    }
                    Ok(MethodCall::WorkspaceFolders) => {
                        Ok(json!(&*language_server!().workspace_folders().await))
                    }
                    Ok(MethodCall::WorkspaceConfiguration(params)) => {
                        let language_server = language_server!();
                        let result: Vec<_> = params
                            .items
                            .iter()
                            .map(|item| {
                                let mut config = language_server.config()?;
                                if let Some(section) = item.section.as_ref() {
                                    // for some reason some lsps send an empty string (observed in 'vscode-eslint-language-server')
                                    if !section.is_empty() {
                                        for part in section.split('.') {
                                            config = config.get(part)?;
                                        }
                                    }
                                }
                                Some(config)
                            })
                            .collect();
                        Ok(json!(result))
                    }
                    Ok(MethodCall::RegisterCapability(params)) => {
                        if let Some(client) = self.editor.language_servers.get_by_id(server_id) {
                            for reg in params.registrations {
                                match reg.method.as_str() {
                                    lsp::notification::DidChangeWatchedFiles::METHOD => {
                                        let Some(options) = reg.register_options else {
                                            continue;
                                        };
                                        let ops: lsp::DidChangeWatchedFilesRegistrationOptions =
                                            match serde_json::from_value(options) {
                                                Ok(ops) => ops,
                                                Err(err) => {
                                                    log::warn!("Failed to deserialize DidChangeWatchedFilesRegistrationOptions: {err}");
                                                    continue;
                                                }
                                            };
                                        self.editor.language_servers.file_event_handler.register(
                                            client.id(),
                                            Arc::downgrade(client),
                                            reg.id,
                                            ops,
                                        )
                                    }
                                    _ => {
                                        // Language Servers based on the `vscode-languageserver-node` library often send
                                        // client/registerCapability even though we do not enable dynamic registration
                                        // for most capabilities. We should send a MethodNotFound JSONRPC error in this
                                        // case but that rejects the registration promise in the server which causes an
                                        // exit. So we work around this by ignoring the request and sending back an OK
                                        // response.
                                        log::warn!("Ignoring a client/registerCapability request because dynamic capability registration is not enabled. Please report this upstream to the language server");
                                    }
                                }
                            }
                        }

                        Ok(serde_json::Value::Null)
                    }
                    Ok(MethodCall::UnregisterCapability(params)) => {
                        for unreg in params.unregisterations {
                            match unreg.method.as_str() {
                                lsp::notification::DidChangeWatchedFiles::METHOD => {
                                    self.editor
                                        .language_servers
                                        .file_event_handler
                                        .unregister(server_id, unreg.id);
                                }
                                _ => {
                                    log::warn!("Received unregistration request for unsupported method: {}", unreg.method);
                                }
                            }
                        }
                        Ok(serde_json::Value::Null)
                    }
                    Ok(MethodCall::ShowDocument(params)) => {
                        let language_server = language_server!();
                        let offset_encoding = language_server.offset_encoding();

                        let result = self.handle_show_document(params, offset_encoding);
                        Ok(json!(result))
                    }
                    Ok(MethodCall::WorkspaceDiagnosticRefresh) => {
                        let server_id = language_server!().id();
                        handlers::diagnostics::request_all_document_diagnostics_for_language_server(
                            &mut self.editor,
                            server_id,
                        );
                        handlers::diagnostics::request_workspace_diagnostics(
                            &mut self.editor,
                            server_id,
                        );

                        Ok(serde_json::Value::Null)
                    }
                    Ok(MethodCall::CodeLensRefresh) => {
                        let server_id = language_server!().id();
                        handlers::code_lenses::refresh_for_language_server(
                            &mut self.editor,
                            server_id,
                        );
                        Ok(serde_json::Value::Null)
                    }
                    Ok(MethodCall::ShowMessageRequest(params)) => {
                        if let Some(actions) = params.actions.filter(|a| !a.is_empty()) {
                            let id = id.clone();
                            let select = ui::Select::new(
                                params.message,
                                actions,
                                (),
                                move |editor, action, event| {
                                    let reply = match event {
                                        ui::PromptEvent::Update => return,
                                        ui::PromptEvent::Validate => Some(action.clone()),
                                        ui::PromptEvent::Abort => None,
                                    };
                                    if let Some(language_server) =
                                        editor.language_server_by_id(server_id)
                                    {
                                        if let Err(err) =
                                            language_server.reply(id.clone(), Ok(json!(reply)))
                                        {
                                            log::error!(
                                                "Failed to send reply to server '{}' request {id}: {err}",
                                                language_server.name()
                                            );
                                        }
                                    }
                                },
                            );
                            self.compositor
                                .replace_or_push("lsp-show-message-request", select);
                            // Avoid sending a reply. The `Select` callback above sends the reply.
                            return;
                        } else {
                            self.handle_show_message(params.typ, params.message);
                            Ok(serde_json::Value::Null)
                        }
                    }
                };

                let language_server = language_server!();
                if let Err(err) = language_server.reply(id.clone(), reply) {
                    log::error!(
                        "Failed to send reply to server '{}' request {id}: {err}",
                        language_server.name()
                    );
                }
            }
            Call::Invalid { id } => log::error!("LSP invalid method call id={:?}", id),
        }
    }

    /// Whether the file of `uri` is open in a window.
    fn shown_in_a_window(&self, uri: &helix_core::Uri) -> bool {
        let Some(path) = uri.as_path() else {
            return true;
        };
        let Some(doc) = self.editor.document_by_path(path) else {
            return false;
        };
        self.editor
            .tree
            .views()
            .any(|(view, _)| view.doc == doc.id())
    }

    fn handle_show_message(&mut self, message_type: lsp::MessageType, message: String) {
        if self.config.load().editor.lsp.display_messages {
            match message_type {
                lsp::MessageType::ERROR => self.editor.set_error(message),
                lsp::MessageType::WARNING => self.editor.set_warning(message),
                _ => self.editor.set_status(message),
            }
        }
    }

    fn handle_show_document(
        &mut self,
        params: lsp::ShowDocumentParams,
        offset_encoding: helix_lsp::OffsetEncoding,
    ) -> lsp::ShowDocumentResult {
        if let lsp::ShowDocumentParams {
            external: Some(true),
            uri,
            ..
        } = params
        {
            self.jobs.callback(crate::open_external_url_callback(uri));
            return lsp::ShowDocumentResult { success: true };
        };

        let lsp::ShowDocumentParams {
            uri,
            selection,
            take_focus,
            ..
        } = params;

        let uri = match helix_core::Uri::try_from(uri) {
            Ok(uri) => uri,
            Err(err) => {
                log::error!("{err}");
                return lsp::ShowDocumentResult { success: false };
            }
        };
        // If `Uri` gets another variant other than `Path` this may not be valid.
        let path = uri.as_path().expect("URIs are valid paths");

        // Determine the focus strategy based on the current UI state and LSP request:
        // 1. If there is no pop-up overlay, jump directly (Replace).
        // 2. If there is a pop-up overlay, unless the LSP forces take_focus, only load in the background (Load) to prevent interruption of input.
        // Note: We assume layer_count() == 1 means only the EditorView is present (no popups/overlays).
        let action = if self.compositor.layer_count() == 1 {
            helix_view::editor::Action::Replace
        } else {
            match take_focus {
                Some(true) => helix_view::editor::Action::Replace,
                _ => helix_view::editor::Action::Load,
            }
        };

        let doc_id = match self.editor.open(path, action) {
            Ok(id) => id,
            Err(err) => {
                log::error!("failed to open path: {:?}: {:?}", uri, err);
                return lsp::ShowDocumentResult { success: false };
            }
        };

        let doc = doc_mut!(self.editor, &doc_id);
        if let Some(range) = selection {
            // TODO: convert inside server
            if let Some(new_range) = lsp_range_to_range(doc.text(), range, offset_encoding) {
                let view = view_mut!(self.editor);

                // we flip the range so that the cursor sits on the start of the symbol
                // (for example start of the function).
                doc.set_selection(view.id, Selection::single(new_range.head, new_range.anchor));
                if action.align_view(view, doc.id()) {
                    align_view(doc, view, Align::Center);
                }
            } else {
                log::warn!("lsp position out of bounds - {:?}", range);
            };
        };
        lsp::ShowDocumentResult { success: true }
    }

    fn restore_term(&mut self) -> std::io::Result<()> {
        use helix_view::graphics::CursorKind;
        self.terminal
            .backend_mut()
            .show_cursor(CursorKind::Block)
            .ok();
        self.terminal.restore()
    }

    #[cfg(all(not(feature = "integration"), not(windows)))]
    pub fn event_stream(&self) -> impl Stream<Item = std::io::Result<TerminalEvent>> + Unpin {
        use termina::{escape::csi, Terminal as _};
        let reader = self.terminal.backend().terminal().event_reader();
        termina::EventStream::new(reader, |event| {
            // Accept either non-escape sequences or theme mode updates.
            !event.is_escape()
                || matches!(
                    event,
                    termina::Event::Csi(csi::Csi::Mode(csi::Mode::ReportTheme(_)))
                )
        })
    }

    #[cfg(all(not(feature = "integration"), windows))]
    pub fn event_stream(&self) -> impl Stream<Item = std::io::Result<TerminalEvent>> + Unpin {
        crossterm::event::EventStream::new()
    }

    #[cfg(feature = "integration")]
    pub fn event_stream(&self) -> impl Stream<Item = std::io::Result<TerminalEvent>> + Unpin {
        use std::{
            pin::Pin,
            task::{Context, Poll},
        };

        /// A dummy stream that never polls as ready.
        pub struct DummyEventStream;

        impl Stream for DummyEventStream {
            type Item = std::io::Result<TerminalEvent>;

            fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                Poll::Pending
            }
        }

        DummyEventStream
    }

    pub async fn run<S>(&mut self, input_stream: &mut S) -> Result<i32, Error>
    where
        S: Stream<Item = std::io::Result<TerminalEvent>> + Unpin,
    {
        // (the terminal's own mode is read before it is claimed)
        #[cfg(all(unix, not(feature = "integration")))]
        if let Some(handover) = TtyHandover::open() {
            self.handover_sequence = Some(handover.sequence.clone());
            self.editor.terminal_handover.install(Box::new(handover));
        }
        self.terminal.claim()?;
        #[cfg(all(unix, not(feature = "integration")))]
        if let Some(sequence) = &self.handover_sequence {
            *sequence.lock().unwrap_or_else(|err| err.into_inner()) =
                self.terminal.backend().handover_sequence();
        }

        self.event_loop(input_stream).await;

        let close_errs = self.close().await;

        self.restore_term()?;

        for err in close_errs {
            self.editor.exit_code = 1;
            eprintln!("Error: {}", err);
        }

        Ok(self.editor.exit_code)
    }

    /// The foreground color of a cell of the (test) terminal.
    #[cfg(feature = "integration")]
    pub fn rendered_fg(&self, x: u16, y: u16) -> helix_view::graphics::Color {
        self.terminal.backend().buffer()[(x, y)].fg
    }

    /// The text currently shown on the (test) terminal, one string per row.
    #[cfg(feature = "integration")]
    pub fn rendered_rows(&self) -> Vec<String> {
        let buffer = self.terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol.as_str())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    /// What was written to the (test) terminal with `write_raw` (graphics protocol images): the
    /// cell and the bytes.
    #[cfg(feature = "integration")]
    pub fn raw_output(&self) -> &[(u16, u16, Vec<u8>)] {
        &self.terminal.backend().raw
    }

    /// The secondary cursors (kitty's multiple cursors protocol) sent to the (test) terminal,
    /// one list per change.
    #[cfg(feature = "integration")]
    pub fn sent_secondary_cursors(&self) -> &[Vec<(u16, u16)>] {
        &self.terminal.backend().multiple_cursors
    }

    /// The window title of the (test) terminal, and the titles saved on its title stack.
    #[cfg(feature = "integration")]
    pub fn terminal_title(&self) -> (&str, &[String]) {
        let backend = self.terminal.backend();
        (&backend.title, &backend.title_stack)
    }

    /// The frames drawn on the (test) terminal so far: what something costs that draws the
    /// editor again (an animation, a timer).
    #[cfg(feature = "integration")]
    pub fn frames_drawn(&self) -> usize {
        self.terminal.backend().frames
    }

    /// The window titles sent to the (test) terminal, one per change.
    #[cfg(feature = "integration")]
    pub fn titles_set(&self) -> &[String] {
        &self.terminal.backend().titles_set
    }

    /// Gives the (test) terminal back as on exit or when suspended (`Ctrl-z`), and claims it
    /// again with a frame, as when resumed.
    #[cfg(feature = "integration")]
    pub async fn suspend_and_resume(&mut self, resume: bool) -> std::io::Result<()> {
        self.restore_term()?;
        if resume {
            self.terminal.claim()?;
            self.render().await;
        }
        Ok(())
    }

    /// Forgets what the editor kept from the frames before (the highlights of the lines in
    /// view), and draws a frame without it.
    #[cfg(feature = "integration")]
    pub async fn render_without_caches(&mut self) {
        if let Some(editor_view) = self.compositor.find::<ui::EditorView>() {
            editor_view.forget_render_caches();
        }
        self.render().await;
    }

    /// The cells of the last frame drawn to the (test) terminal.
    #[cfg(feature = "integration")]
    pub fn rendered_cells(&self) -> Vec<tui::buffer::Cell> {
        self.terminal.backend().buffer().content.clone()
    }

    /// A cell of the last frame drawn to the (test) terminal.
    #[cfg(feature = "integration")]
    pub fn rendered_cell(&self, x: u16, y: u16) -> &tui::buffer::Cell {
        &self.terminal.backend().buffer()[(x, y)]
    }

    /// Resizes the (test) terminal as a terminal resize event would, then draws a frame.
    #[cfg(feature = "integration")]
    pub async fn resize_terminal(&mut self, width: u16, height: u16) {
        self.terminal.backend_mut().resize(width, height);
        let area = Rect::new(0, 0, width, height);
        self.terminal
            .resize(area)
            .expect("Unable to resize the test terminal");
        self.compositor.resize(area);
        let mut cx = crate::compositor::Context {
            editor: &mut self.editor,
            jobs: &mut self.jobs,
            scroll: None,
            plugin_manager: Some(self.plugin_manager.clone()),
        };
        self.compositor
            .handle_event(&Event::Resize(width, height), &mut cx);
        self.render().await;
    }

    /// Sets the pixel size of a cell reported by the (test) terminal.
    #[cfg(feature = "integration")]
    pub fn set_cell_size(&mut self, size: Option<(u16, u16)>) {
        self.terminal.backend_mut().cell_size = size;
    }

    /// Sets whether the (test) terminal answers that it has the kitty graphics protocol.
    #[cfg(feature = "integration")]
    pub fn set_kitty_graphics(&mut self, supported: bool) {
        self.terminal.backend_mut().kitty_graphics = supported;
    }

    /// Listens for `hx --remote` on `path`, and tells the programs Helix starts where
    /// (`HELIX_LISTEN`).
    #[cfg(unix)]
    pub fn listen(&mut self, path: &std::path::Path) -> std::io::Result<()> {
        let server = crate::remote::listen(path)?;
        std::env::set_var(crate::remote::ENV_VAR, server.path());
        self.remote = Some(server);
        Ok(())
    }

    /// The socket `hx --remote` reaches this Helix on, if it listens.
    pub fn remote_socket(&self) -> Option<&std::path::Path> {
        #[cfg(unix)]
        return self.remote.as_ref().map(|server| server.path());
        #[cfg(not(unix))]
        return None;
    }

    /// Does what `hx --remote` asked, and answers.
    fn handle_remote(&mut self, incoming: crate::remote::Incoming) {
        use crate::remote::{Request, Response};
        let response = match incoming.request {
            Request::Ping => Response::ok("pong"),
            Request::Open { files, how } => self.remote_open(files, how),
            Request::Command { line } => {
                let mut cx = crate::compositor::Context {
                    editor: &mut self.editor,
                    jobs: &mut self.jobs,
                    scroll: None,
                    plugin_manager: Some(self.plugin_manager.clone()),
                };
                match crate::commands::typed::execute_command_line(
                    &mut cx,
                    &line,
                    crate::ui::PromptEvent::Validate,
                ) {
                    Ok(()) => Response::ok(
                        self.editor
                            .get_status()
                            .filter(|(_, severity)| **severity != Severity::Error)
                            .map(|(message, _)| message.to_string())
                            .unwrap_or_default(),
                    ),
                    Err(err) => {
                        self.editor.set_error(err.to_string());
                        Response::error(err.to_string())
                    }
                }
            }
        };
        let _ = incoming.reply.send(response);
    }

    /// Opens files for `hx --remote`, at the positions given.
    fn remote_open(
        &mut self,
        files: Vec<(PathBuf, Vec<(usize, usize)>)>,
        how: crate::remote::OpenHow,
    ) -> crate::remote::Response {
        use crate::remote::{OpenHow, Response};
        let action = match how {
            OpenHow::Replace => helix_view::editor::Action::Replace,
            OpenHow::VerticalSplit => helix_view::editor::Action::VerticalSplit,
            OpenHow::HorizontalSplit => helix_view::editor::Action::HorizontalSplit,
        };
        let mut opened = Vec::new();
        let mut errors = Vec::new();
        for (path, positions) in files {
            if path.is_dir() {
                errors.push(format!("{} is a folder", path.display()));
                continue;
            }
            match self.editor.open(&path, action) {
                Ok(doc_id) => {
                    if !positions.is_empty() {
                        let view_id = self.editor.tree.focus;
                        let doc = doc_mut!(self.editor, &doc_id);
                        let selection = positions
                            .into_iter()
                            .map(|(row, col)| {
                                Range::point(pos_at_coords(
                                    doc.text().slice(..),
                                    helix_core::Position::new(row, col),
                                    true,
                                ))
                            })
                            .collect();
                        doc.set_selection(view_id, selection);
                    }
                    let (view, doc) = current!(self.editor);
                    align_view(doc, view, Align::Center);
                    opened.push(path);
                }
                Err(err) => errors.push(format!("{}: {err}", path.display())),
            }
        }
        // the keyboard goes to the file opened, not a panel
        if !opened.is_empty() {
            self.editor.explorer_panel.focused = false;
        }
        let message = match opened.as_slice() {
            [] => String::new(),
            [one] => format!("Opened {}", one.display()),
            many => format!("Opened {} files", many.len()),
        };
        if errors.is_empty() {
            self.editor.set_status(message.clone());
            Response::ok(message)
        } else {
            let error = errors.join("; ");
            self.editor.set_error(error.clone());
            Response::error(error)
        }
    }

    pub async fn close(&mut self) -> Vec<anyhow::Error> {
        // [NOTE] we intentionally do not return early for errors because we
        //        want to try to run as much cleanup as we can, regardless of
        //        errors along the way
        let mut errs = Vec::new();

        // Plugins hear of it first: what they save is still written below.
        self.fire_plugin_event_now(PluginEvent::with_fields(EventType::OnExit, Vec::new()));

        if let Err(err) = self
            .jobs
            .finish(&mut self.editor, Some(&mut self.compositor))
            .await
        {
            log::error!("Error executing job: {}", err);
            errs.push(err);
        };

        if let Err(err) = self.editor.flush_writes().await {
            log::error!("Error writing: {}", err);
            errs.push(err);
        }

        self.editor.close_language_servers(None).await;

        // Where the cursor was last in the files still open (`:q` closed none of them when
        // Helix was stopped by a signal).
        self.editor.note_last_positions();

        // The recent files noted and not yet written (a tiny file).
        self.editor.flush_recent_files();

        errs
    }
}

impl ui::menu::Item for lsp::MessageActionItem {
    type Data = ();
    fn format(&self, _data: &Self::Data) -> tui::widgets::Row<'_> {
        self.title.as_str().into()
    }
}

#[cfg(test)]
mod frame_tests {
    use super::needs_frame;
    use helix_view::input::{Event, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
    use helix_view::keyboard::KeyModifiers;

    fn mouse(kind: MouseEventKind) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column: 3,
            row: 4,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn plain_mouse_moves_draw_no_frame() {
        let moved: bool = needs_frame(&mouse(MouseEventKind::Moved), true);
        assert!(!moved);
        // what changes things still draws, when consumed
        let click: bool = needs_frame(&mouse(MouseEventKind::Down(MouseButton::Left)), true);
        assert!(click);
        let drag: bool = needs_frame(&mouse(MouseEventKind::Drag(MouseButton::Left)), true);
        assert!(drag);
        let scroll: bool = needs_frame(&mouse(MouseEventKind::ScrollDown), true);
        assert!(scroll);
        let key: bool = needs_frame(&Event::Key("j".parse::<KeyEvent>().unwrap()), true);
        assert!(key);
        // ignored by every layer: nothing to draw
        let ignored: bool = needs_frame(&mouse(MouseEventKind::Down(MouseButton::Left)), false);
        assert!(!ignored);
    }
}

/// What a message of a language server changes on screen, and so when it is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspRedraw {
    /// Something in view (the diagnostics of a file in a window, a message, an edit): with the
    /// next frame.
    Now,
    /// Only what is not in view, or only how far some work is (the spinner, the status of a
    /// server indexing): with a frame in [`Self::LATER`], shared by all the messages that come
    /// meanwhile, instead of a frame for each of them.
    Later,
    /// Nothing on screen (a log message): no frame.
    Never,
}

impl LspRedraw {
    /// How long [`Self::Later`] waits: about the spinner's pace.
    pub const LATER: std::time::Duration = std::time::Duration::from_millis(100);
}

/// Gives the terminal to a shell command the editor waits for (see `terminal_handover`): writes
/// what the backend's `restore` writes but the screen (the editor's stays on it, under the
/// program), then sets the terminal's own mode back (the one it had before the editor claimed
/// it). The application claims the terminal again before its next frame.
#[cfg(all(unix, not(feature = "integration")))]
struct TtyHandover {
    tty: std::fs::File,
    original: libc::termios,
    sequence: Arc<std::sync::Mutex<String>>,
}

#[cfg(all(unix, not(feature = "integration")))]
impl TtyHandover {
    /// The terminal (`/dev/tty`) and its mode now: before the editor claims it. `None` without
    /// a terminal.
    fn open() -> Option<Self> {
        use std::os::fd::AsRawFd;
        let tty = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .ok()?;
        // SAFETY: `termios` is plain data that `tcgetattr` fills in for a valid descriptor.
        let mut original: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(tty.as_raw_fd(), &mut original) } != 0 {
            return None;
        }
        Some(Self {
            tty,
            original,
            sequence: Default::default(),
        })
    }
}

#[cfg(all(unix, not(feature = "integration")))]
impl helix_view::terminal_handover::Handover for TtyHandover {
    fn release(&mut self) -> std::io::Result<()> {
        use std::{io::Write, os::fd::AsRawFd};
        let sequence = self
            .sequence
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        // (and the cursor shown: the editor may have hidden it)
        self.tty.write_all(sequence.as_bytes())?;
        self.tty.write_all(b"\x1b[?25h")?;
        self.tty.flush()?;
        // SAFETY: a valid descriptor and the `termios` `tcgetattr` filled in.
        if unsafe { libc::tcsetattr(self.tty.as_raw_fd(), libc::TCSANOW, &self.original) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

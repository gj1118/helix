use std::borrow::Cow;

use helix_core::command_line::{ExpansionKind, Token, TokenKind, Tokenizer};

use anyhow::{anyhow, bail, ensure, Result};

use crate::Editor;

/// Variables that can be expanded in the command mode (`:`) via the expansion syntax.
///
/// For example `%{cursor_line}`.
//
// To add a new variable follow these steps:
//
// * Add the new enum member to `Variable` below.
// * Add an item to the `VARIANTS` constant - this enables completion.
// * Add a branch in `Variable::as_str`, converting the name from TitleCase to snake_case.
// * Add a branch in `Variable::from_name` with the reverse association.
// * Add a branch in the `expand_variable` function to read the value from the editor.
// * Add the new variable to the documentation in `book/src/command-line.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variable {
    /// The one-indexed line number of the primary cursor in the currently focused document.
    CursorLine,
    /// The one-indexed column number of the primary cursor in the currently focused document.
    ///
    /// Note that this is the count of grapheme clusters from the start of the line (regardless of
    /// softwrap) - the same as the `position` element in the statusline.
    CursorColumn,
    /// The display name of the currently focused document.
    ///
    /// This corresponds to `crate::Document::display_name`.
    BufferName,
    /// The absolute path of the currently focused document. For scratch buffers this will default
    /// to the current working directory.
    FilePathAbsolute,
    /// A string containing the line-ending of the currently focused document.
    LineEnding,
    /// Curreng working directory
    CurrentWorkingDirectory,
    /// Nearest ancestor directory of the current working directory that contains `.git`, `.svn`, `jj` or `.helix`
    WorkspaceDirectory,
    // The name of current buffers language as set in `languages.toml`
    Language,
    // Primary selection
    Selection,
    // The one-indexed line number of the start of the primary selection in the currently focused document.
    SelectionLineStart,
    // The one-indexed line number of the end of the primary selection in the currently focused document.
    SelectionLineEnd,
}

impl Variable {
    pub const VARIANTS: &'static [Self] = &[
        Self::CursorLine,
        Self::CursorColumn,
        Self::BufferName,
        Self::FilePathAbsolute,
        Self::LineEnding,
        Self::CurrentWorkingDirectory,
        Self::WorkspaceDirectory,
        Self::Language,
        Self::Selection,
        Self::SelectionLineStart,
        Self::SelectionLineEnd,
    ];

    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::CursorLine => "cursor_line",
            Self::CursorColumn => "cursor_column",
            Self::BufferName => "buffer_name",
            Self::FilePathAbsolute => "file_path_absolute",
            Self::LineEnding => "line_ending",
            Self::CurrentWorkingDirectory => "current_working_directory",
            Self::WorkspaceDirectory => "workspace_directory",
            Self::Language => "language",
            Self::Selection => "selection",
            Self::SelectionLineStart => "selection_line_start",
            Self::SelectionLineEnd => "selection_line_end",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s {
            "cursor_line" => Some(Self::CursorLine),
            "cursor_column" => Some(Self::CursorColumn),
            "buffer_name" => Some(Self::BufferName),
            "file_path_absolute" => Some(Self::FilePathAbsolute),
            "line_ending" => Some(Self::LineEnding),
            "workspace_directory" => Some(Self::WorkspaceDirectory),
            "current_working_directory" => Some(Self::CurrentWorkingDirectory),
            "language" => Some(Self::Language),
            "selection" => Some(Self::Selection),
            "selection_line_start" => Some(Self::SelectionLineStart),
            "selection_line_end" => Some(Self::SelectionLineEnd),
            _ => None,
        }
    }
}

/// Expands the given command line token.
///
/// Note that the lifetime of the expanded variable is only bound to the input token and not the
/// `Editor`. See `expand_variable` below for more discussion of lifetimes.
pub fn expand<'a>(editor: &Editor, token: Token<'a>) -> Result<Cow<'a, str>> {
    // Note: see the `TokenKind` documentation for more details on how each branch should expand.
    match token.kind {
        TokenKind::Unquoted | TokenKind::Quoted(_) => Ok(token.content),
        TokenKind::Expansion(ExpansionKind::Variable) => {
            let var = Variable::from_name(&token.content)
                .ok_or_else(|| anyhow!("unknown variable '{}'", token.content))?;

            expand_variable(editor, var)
        }
        TokenKind::Expansion(ExpansionKind::Unicode) => {
            if let Some(ch) = u32::from_str_radix(token.content.as_ref(), 16)
                .ok()
                .and_then(char::from_u32)
            {
                Ok(Cow::Owned(ch.to_string()))
            } else {
                Err(anyhow!(
                    "could not interpret '{}' as a Unicode character code",
                    token.content
                ))
            }
        }
        TokenKind::Expand => expand_inner(editor, token.content),
        TokenKind::Expansion(ExpansionKind::Shell) => expand_shell(editor, token.content),
        TokenKind::Expansion(ExpansionKind::Register) => expand_register(editor, token.content),
        TokenKind::Expansion(ExpansionKind::Arg) => expand_arg(editor, token.content),
        // Note: see the docs for this variant.
        TokenKind::ExpansionKind => unreachable!(
            "expansion name tokens cannot be emitted when command line validation is enabled"
        ),
    }
}

/// Expand a shell command.
pub fn expand_shell<'a>(editor: &Editor, content: Cow<'a, str>) -> Result<Cow<'a, str>> {
    // Recursively expand the expansion's content before executing the shell command.
    let content = expand_inner(editor, content)?;

    let config = editor.config();
    // Waited for however long it runs, as in upstream Helix. The terminal is given to it
    // meanwhile (normal screen and mode, see `terminal_handover`), so the command may be a
    // program the user works in (yazi, fzf...), reached through /dev/tty.
    editor.terminal_handover.release();
    let output = run_shell(&config.shell, content.as_ref(), None)?;

    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();

    if !output.stderr.is_empty() {
        log::warn!(
            "Shell expansion command `{content}` failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Trim exactly one trailing line ending if it exists.
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }

    Ok(Cow::Owned(text))
}

/// Runs `cmd` with `shell` and returns its output, or, with a `timeout`, fails once it has
/// run that long (killing it). Its output is read on threads of their own, so a command
/// writing more than a pipe holds never blocks.
fn run_shell(
    shell: &[String],
    cmd: &str,
    timeout: Option<std::time::Duration>,
) -> Result<std::process::Output> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let Some((program, args)) = shell.split_first() else {
        bail!("No shell set");
    };
    let mut child = Command::new(program)
        .args(args)
        .arg(cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| anyhow!("Failed to start shell: {err}"))?;
    fn drain(pipe: Option<impl Read + Send + 'static>) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = std::sync::mpsc::channel();
        if let Some(mut pipe) = pipe {
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                let _ = pipe.read_to_end(&mut bytes);
                let _ = tx.send(bytes);
            });
        }
        rx
    }
    let (stdout, stderr) = (drain(child.stdout.take()), drain(child.stderr.take()));
    let status = match timeout {
        None => child.wait()?,
        Some(timeout) => {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(status) = child.try_wait()? {
                    break status;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!(
                        "`{cmd}` was stopped after {} seconds",
                        timeout.as_secs_f32()
                    );
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    };
    // A background process the command started may keep the pipes open: what it wrote
    // within a moment is taken, it is not waited for.
    let collect = |rx: std::sync::mpsc::Receiver<Vec<u8>>| {
        rx.recv_timeout(Duration::from_millis(500))
            .unwrap_or_default()
    };
    Ok(std::process::Output {
        status,
        stdout: collect(stdout),
        stderr: collect(stderr),
    })
}

/// Expand a positional argument of the custom command being run.
pub fn expand_arg<'a>(editor: &Editor, content: Cow<'a, str>) -> Result<Cow<'a, str>> {
    let Some(args) = &editor.command_args else {
        bail!("`%arg{{..}}` can only be used in custom commands");
    };
    let index: usize = content
        .trim()
        .parse()
        .map_err(|_| anyhow!("Invalid argument index `{content}`: expected a number"))?;
    // A missing argument expands to nothing.
    Ok(Cow::Owned(args.get(index).cloned().unwrap_or_default()))
}

/// Expand a register's contents
pub fn expand_register<'a>(editor: &Editor, content: Cow<'a, str>) -> Result<Cow<'a, str>> {
    let mut chars = content.chars();
    let Some(r) = chars.next() else {
        bail!("Missing register name");
    };
    ensure!(
        chars.next().is_none(),
        "Invalid register `{content}`: should only be a single character"
    );
    match editor.registers.read(r, editor) {
        Some(values) => Ok(Cow::Owned(values.collect())),
        None => Ok(Cow::Borrowed("")),
    }
}

/// Expand a token's contents recursively.
fn expand_inner<'a>(editor: &Editor, content: Cow<'a, str>) -> Result<Cow<'a, str>> {
    let mut escaped = String::new();
    // Whether anything was expanded or unescaped. An expansion may be empty, so
    // `escaped.is_empty()` alone cannot tell.
    let mut changed = false;
    let mut start = 0;

    while let Some(offset) = content[start..].find('%') {
        let idx = start + offset;
        if content.as_bytes().get(idx + '%'.len_utf8()).copied() == Some(b'%') {
            // Treat two percents in a row as an escaped percent.
            escaped.push_str(&content[start..=idx]);
            changed = true;
            // Skip over both percents.
            start = idx + ('%'.len_utf8() * 2);
        } else {
            // Otherwise interpret the percent as an expansion. Push up to (but not
            // including) the percent token.
            escaped.push_str(&content[start..idx]);
            // Then parse the expansion,
            let mut tokenizer = Tokenizer::new(&content[idx..], true);
            let token = tokenizer
                .parse_percent_token()
                .unwrap()
                .map_err(|err| anyhow!("{err}"))?;
            // expand it (this is the recursive part),
            let expanded = expand(editor, token)?;
            escaped.push_str(expanded.as_ref());
            changed = true;
            // and move forward to the end of the expansion.
            start = idx + tokenizer.pos();
        }
    }

    if changed {
        escaped.push_str(&content[start..]);
        Ok(Cow::Owned(escaped))
    } else {
        Ok(content)
    }
}

// Note: the lifetime of the expanded variable (the `Cow`) must not be tied to the lifetime of
// the borrow of `Editor`. That would prevent commands from mutating the `Editor` until the
// command consumed or cloned all arguments - this is poor ergonomics. A sensible thing for this
// function to return then, instead, would normally be a `String`. We can return some statically
// known strings like the scratch buffer name or line ending strings though, so this function
// returns a `Cow<'static, str>` instead.
fn expand_variable(editor: &Editor, variable: Variable) -> Result<Cow<'static, str>> {
    let (view, doc) = current_ref!(editor);
    let text = doc.text().slice(..);

    match variable {
        Variable::CursorLine => {
            let cursor_line = doc.selection(view.id).primary().cursor_line(text);
            Ok(Cow::Owned((cursor_line + 1).to_string()))
        }
        Variable::CursorColumn => {
            let cursor = doc.selection(view.id).primary().cursor(text);
            let position = helix_core::coords_at_pos(text, cursor);
            Ok(Cow::Owned((position.col + 1).to_string()))
        }
        Variable::BufferName => {
            // Note: usually we would use `Document::display_name` but we can statically borrow
            // the scratch buffer name by partially reimplementing `display_name`.
            if let Some(path) = doc.relative_path() {
                Ok(Cow::Owned(path.to_string_lossy().into_owned()))
            } else {
                Ok(Cow::Borrowed(crate::document::SCRATCH_BUFFER_NAME))
            }
        }
        Variable::FilePathAbsolute => {
            let path = match doc.path() {
                Some(path) => path.to_owned(),
                None => helix_stdx::env::current_working_dir(),
            }
            .to_string_lossy()
            .to_string();
            Ok(Cow::Owned(path))
        }
        Variable::LineEnding => Ok(Cow::Borrowed(doc.line_ending.as_str())),
        Variable::CurrentWorkingDirectory => Ok(std::borrow::Cow::Owned(
            helix_stdx::env::current_working_dir()
                .to_string_lossy()
                .to_string(),
        )),
        Variable::WorkspaceDirectory => Ok(std::borrow::Cow::Owned(
            helix_loader::find_workspace()
                .0
                .to_string_lossy()
                .to_string(),
        )),
        Variable::Language => Ok(match doc.language_name() {
            Some(lang) => Cow::Owned(lang.to_owned()),
            None => Cow::Borrowed("text"),
        }),
        Variable::Selection => Ok(Cow::Owned(
            doc.selection(view.id).primary().fragment(text).to_string(),
        )),
        Variable::SelectionLineStart => {
            let start_line = doc.selection(view.id).primary().line_range(text).0;
            Ok(Cow::Owned((start_line + 1).to_string()))
        }
        Variable::SelectionLineEnd => {
            let end_line = doc.selection(view.id).primary().line_range(text).1;
            Ok(Cow::Owned((end_line + 1).to_string()))
        }
    }
}

/// Whether `content` (as [`Token::expand`] would expand it) runs a shell command: a `%sh{...}`
/// expansion. For text expanded often, the window title say, where running one would block the
/// editor each time. An expansion that does not parse is not a shell command (expanding it
/// fails).
pub fn has_shell_expansion(content: &str) -> bool {
    let mut start = 0;
    while let Some(offset) = content[start..].find('%') {
        let idx = start + offset;
        if content.as_bytes().get(idx + 1).copied() == Some(b'%') {
            start = idx + 2;
            continue;
        }
        let mut tokenizer = Tokenizer::new(&content[idx..], true);
        match tokenizer.parse_percent_token() {
            Some(Ok(token)) => {
                if token.kind == TokenKind::Expansion(ExpansionKind::Shell) {
                    return true;
                }
            }
            _ => return false,
        }
        start = idx + tokenizer.pos().max(1);
    }
    false
}

#[cfg(test)]
mod shell_expansion_tests {
    use super::{has_shell_expansion, run_shell};

    #[cfg(unix)]
    #[test]
    fn shell_commands_are_stopped_at_a_timeout_when_given_one() {
        use std::time::{Duration, Instant};
        let shell = ["sh".to_string(), "-c".to_string()];
        // a quick command: its output, whatever its size
        let output = run_shell(&shell, "printf hi; head -c 200000 /dev/zero", None).unwrap();
        assert!(output.status.success());
        assert_eq!(&output.stdout[..2], b"hi");
        assert_eq!(output.stdout.len(), 200_002_usize);
        // one that never ends: stopped, not waited for
        let start = Instant::now();
        let err = run_shell(&shell, "sleep 30", Some(Duration::from_millis(200))).unwrap_err();
        let elapsed: Duration = start.elapsed();
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        assert_eq!(err.to_string(), "`sleep 30` was stopped after 0.2 seconds");
        // no shell
        let err = run_shell(&[], "true", None).unwrap_err();
        assert_eq!(err.to_string(), "No shell set");
    }

    #[test]
    fn shell_expansions_are_found() {
        let cases: [(&str, bool); 9] = [
            ("hx %{buffer_name}:%{cursor_line}", false),
            ("plain title", false),
            ("%sh{git branch --show-current}", true),
            ("hx %{buffer_name} %sh(date)", true),
            // an escaped percent is no expansion
            ("100%%sh{x}", false),
            ("%reg{a} %u{2192}", false),
            // after another expansion, with other delimiters
            ("%{buffer_name}%sh[pwd]", true),
            // does not parse: expanding it fails, it runs nothing
            ("%sh{unclosed", false),
            ("", false),
        ];
        for (content, expected) in cases {
            let found: bool = has_shell_expansion(content);
            assert_eq!(found, expected, "{content:?}");
        }
    }
}

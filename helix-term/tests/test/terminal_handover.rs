//! A blocking shell command gets the terminal (see `helix_view::terminal_handover`), and the
//! next frame claims it again.

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use helix_term::application::Application;
use helix_view::terminal_handover::Handover;

use super::*;

/// Counts the times the terminal was given back.
struct Counting(Arc<AtomicUsize>);

impl Handover for Counting {
    fn release(&mut self) -> std::io::Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// An app whose terminal hand-off counts in the returned counter.
fn app() -> anyhow::Result<(Application, Arc<AtomicUsize>)> {
    let app = helpers::AppBuilder::new()
        .with_input_text("#[a|]#\n")
        .build()?;
    let count = Arc::new(AtomicUsize::new(0));
    app.editor
        .terminal_handover
        .install(Box::new(Counting(count.clone())));
    Ok((app, count))
}

/// The times the terminal was given back after `keys`, which must have been claimed again.
async fn releases(keys: &str) -> anyhow::Result<usize> {
    let (mut app, count) = app()?;
    test_key_sequence(
        &mut app,
        Some(keys),
        Some(&|app| {
            assert!(
                !app.editor.terminal_handover.is_released(),
                "the frame after the key claims the terminal again"
            );
        }),
        false,
    )
    .await?;
    Ok(count.load(Ordering::SeqCst))
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn shell_commands_get_the_terminal() -> anyhow::Result<()> {
    for keys in [
        ":echo %sh{echo hi}<ret>",
        ":insert-output echo hi<ret>",
        ":append-output echo hi<ret>",
        ":pipe echo hi<ret>",
        ":pipe-to cat<ret>",
        ":sh echo hi<ret>",
    ] {
        let released: usize = releases(keys).await?;
        assert_eq!(released, 1, "{keys}");
    }
    Ok(())
}

/// Two shell commands of one key: the terminal is given back once, until a frame claims it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_terminal_is_given_back_once_per_key() -> anyhow::Result<()> {
    let released: usize = releases(":echo %sh{echo a} %sh{echo b}<ret>").await?;
    assert_eq!(released, 1);
    // one per key
    let released: usize = releases(":echo %sh{echo a}<ret>:echo %sh{echo b}<ret>").await?;
    assert_eq!(released, 2);
    Ok(())
}

/// Keys that run no shell command keep the terminal.
#[tokio::test(flavor = "multi_thread")]
async fn other_keys_keep_the_terminal() -> anyhow::Result<()> {
    let released: usize = releases("ihello<esc>:echo hi<ret>").await?;
    assert_eq!(released, 0);
    Ok(())
}

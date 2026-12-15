//! Handing the terminal to a shell command the editor waits for.
//!
//! A blocking shell command (`%sh{...}`, `:sh`, `:insert-output`, `:append-output`, `:pipe`,
//! `:pipe-to`) may be a program that works in the terminal: yazi, lazygit, fzf. Before it runs,
//! the terminal is given back as it is when the editor is suspended: the normal screen, the
//! terminal's own mode (not raw), no mouse capture or keyboard extensions. The program then
//! starts on a clean screen, whatever it does with it. The application claims the terminal
//! again, and draws the whole screen, before its next frame.
//!
//! The application installs what releases the terminal (see [`Handover`]); without it (a test
//! terminal, or a platform where the editor can't do it) releasing does nothing.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};

/// What gives the terminal back for a shell command.
pub trait Handover: Send {
    fn release(&mut self) -> std::io::Result<()>;
}

/// The [`Handover`] of an editor, and whether the terminal is given back.
#[derive(Default)]
pub struct TerminalHandover {
    handover: Mutex<Option<Box<dyn Handover>>>,
    released: AtomicBool,
}

impl std::fmt::Debug for TerminalHandover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalHandover")
            .field("released", &self.is_released())
            .finish_non_exhaustive()
    }
}

impl TerminalHandover {
    pub fn install(&self, handover: Box<dyn Handover>) {
        *self.handover.lock().unwrap_or_else(|err| err.into_inner()) = Some(handover);
    }

    /// Gives the terminal back for a shell command about to run, unless it is already (an
    /// earlier command of the same key). Nothing without an installed [`Handover`].
    pub fn release(&self) {
        let mut handover = self.handover.lock().unwrap_or_else(|err| err.into_inner());
        let Some(handover) = handover.as_mut() else {
            return;
        };
        if self.released.load(Ordering::Acquire) {
            return;
        }
        match handover.release() {
            Ok(()) => self.released.store(true, Ordering::Release),
            Err(err) => log::error!("failed to give the terminal to a shell command: {err}"),
        }
    }

    /// Whether the terminal is given back, and not claimed again yet.
    pub fn is_released(&self) -> bool {
        self.released.load(Ordering::Acquire)
    }

    /// Whether the terminal was given back, which the application then claims again: it
    /// is not given back anymore.
    pub fn take_released(&self) -> bool {
        self.released.swap(false, Ordering::AcqRel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicUsize, Arc};

    struct Counting(Arc<AtomicUsize>);

    impl Handover for Counting {
        fn release(&mut self) -> std::io::Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn the_terminal_is_released_once_until_claimed_again() {
        let handover = TerminalHandover::default();
        // nothing installed: nothing to release
        handover.release();
        assert!(!handover.is_released());

        let count = Arc::new(AtomicUsize::new(0));
        handover.install(Box::new(Counting(count.clone())));
        handover.release();
        handover.release();
        let released: usize = count.load(Ordering::SeqCst);
        assert_eq!(released, 1, "already released: not again");
        assert!(handover.is_released());

        assert!(handover.take_released());
        assert!(!handover.is_released());
        assert!(!handover.take_released());
        handover.release();
        let released: usize = count.load(Ordering::SeqCst);
        assert_eq!(released, 2, "claimed again: released again");
    }
}

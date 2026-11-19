use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;

/// What shells report for a command that SIGINT ended.
const EXIT_CODE: i32 = 130;

/// The command's SIGINT handling. A signal sets the flag, which asks the run
/// to stop. After [`Interrupt::quit_on_next`], a signal exits the process.
pub struct Interrupt {
    interrupted: Arc<AtomicBool>,
    quit_on_next: Arc<AtomicBool>,
}

impl Interrupt {
    /// A process can do this once.
    pub fn install() -> Result<Self> {
        let interrupt = Interrupt {
            interrupted: Arc::new(AtomicBool::new(false)),
            quit_on_next: Arc::new(AtomicBool::new(false)),
        };
        let interrupted = interrupt.interrupted.clone();
        let quit_on_next = interrupt.quit_on_next.clone();
        ctrlc::set_handler(move || {
            if quit_on_next.load(Ordering::SeqCst) {
                std::process::exit(EXIT_CODE);
            }
            interrupted.store(true, Ordering::SeqCst);
        })?;
        Ok(interrupt)
    }

    pub fn flag(&self) -> Arc<AtomicBool> {
        self.interrupted.clone()
    }

    /// Call this once the run is over and nothing is left that has to be
    /// cleaned up, since exiting runs no destructors.
    pub fn quit_on_next(self) {
        self.quit_on_next.store(true, Ordering::SeqCst);
    }
}

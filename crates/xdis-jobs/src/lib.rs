//! Job kinds (plan.md §4, "The Job trait"). So far: the worker side of `comics-avif` (E2.4), which
//! encodes one chunk of pages; and `exec`, one command per file, behind `xdis run command` (E9) and `xd` (E13).

pub mod comics;
pub mod exec;
pub mod process;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Cancels a running task. Clones share one flag.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Why a task failed, which decides whether it is retried (plan.md E5.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    /// Might succeed if tried again: I/O trouble, a lost process.
    Transient,
    /// The input itself is the problem: the same task fails the same way again.
    Deterministic,
    /// This worker cannot run the task: a tool or a file it needs is missing.
    Capability,
}

impl FailureClass {
    pub fn as_str(self) -> &'static str {
        match self {
            FailureClass::Transient => "transient",
            FailureClass::Deterministic => "deterministic",
            FailureClass::Capability => "capability",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TaskError {
    #[error("{message}")]
    Failed { class: FailureClass, message: String },
    #[error("cancelled")]
    Cancelled,
}

impl TaskError {
    pub fn failed(class: FailureClass, message: impl Into<String>) -> Self {
        TaskError::Failed {
            class,
            message: message.into(),
        }
    }
}

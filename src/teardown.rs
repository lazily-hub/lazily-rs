//! Teardown that finishes when user code panics.

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use crate::context::SlotId;

/// Runs steps that each may panic, and keeps the first panic for the end.
#[derive(Default)]
struct FirstPanic(Option<Box<dyn Any + Send>>);

impl FirstPanic {
    fn run(&mut self, step: impl FnOnce()) {
        if let Err(panic) = catch_unwind(AssertUnwindSafe(step)) {
            self.0.get_or_insert(panic);
        }
    }

    /// Lets the first panic go on, unless the thread unwinds already: a second
    /// one would abort the process.
    fn resume(self) {
        if let Some(panic) = self.0
            && !std::thread::panicking()
        {
            resume_unwind(panic);
        }
    }
}

/// Ends a teardown scope of any context: disposes all of `owned`, also when
/// user code panics.
pub(crate) fn dispose_owned(owned: Vec<SlotId>, dispose: impl Fn(SlotId)) {
    let mut first = FirstPanic::default();
    // Reverse creation order: dependents before what they read, so a scope
    // does not transiently dangle inside itself while tearing down.
    for id in owned.into_iter().rev() {
        first.run(|| dispose(id));
    }
    first.resume();
}

/// Ends an effect that has left its context: drops what it captured, and then
/// runs its last cleanup, also when that drop panics.
///
/// Both are user code and may use the context, so no lock of it may be held.
pub(crate) fn end_effect(captured: impl Sized, cleanup: Option<impl FnOnce()>) {
    let mut first = FirstPanic::default();
    first.run(|| drop(captured));
    if let Some(cleanup) = cleanup {
        first.run(cleanup);
    }
    first.resume();
}

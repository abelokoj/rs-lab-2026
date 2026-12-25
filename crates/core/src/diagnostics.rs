//! Warnings about input that broke a rule but could still be read.

use std::sync::{Arc, Mutex, MutexGuard};

/// Warnings kept between two calls of [`Diagnostics::take`]. A damaged file can cause millions.
const MAX_WARNINGS: usize = 1000;

/// Collects warnings from any thread. Clones share one list.
///
/// Only the first 1000 warnings are kept; the rest are counted.
#[derive(Debug, Clone, Default)]
pub struct Diagnostics {
    state: Arc<Mutex<State>>,
}

#[derive(Debug, Default)]
struct State {
    warnings: Vec<String>,
    dropped: usize,
}

impl Diagnostics {
    /// Creates an empty list.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a warning.
    pub fn warn(&self, message: impl Into<String>) {
        let message = message.into();
        let mut state = self.lock();
        if state.warnings.len() < MAX_WARNINGS {
            state.warnings.push(message);
        } else {
            state.dropped = state.dropped.saturating_add(1);
        }
    }

    /// Removes and returns the warnings in the order they came.
    ///
    /// If some did not fit, one more line says how many.
    #[must_use]
    pub fn take(&self) -> Vec<String> {
        let State {
            mut warnings,
            dropped,
        } = std::mem::take(&mut *self.lock());
        if dropped > 0 {
            warnings.push(format!("{dropped} more warnings were left out"));
        }
        warnings
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("diagnostics lock poisoned")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warnings_from_all_clones_arrive_once() {
        let diagnostics = Diagnostics::new();
        diagnostics.clone().warn("first");
        diagnostics.warn(String::from("second"));
        assert_eq!(diagnostics.take(), ["first", "second"]);
        assert!(diagnostics.take().is_empty());
    }

    #[test]
    fn a_flood_of_warnings_is_bounded() {
        let diagnostics = Diagnostics::new();
        for _ in 0..MAX_WARNINGS + 5 {
            diagnostics.warn("again");
        }
        let warnings = diagnostics.take();
        assert_eq!(warnings.len(), MAX_WARNINGS + 1);
        assert_eq!(
            warnings.last().map(String::as_str),
            Some("5 more warnings were left out")
        );
    }
}

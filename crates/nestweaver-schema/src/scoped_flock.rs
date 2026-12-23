//! Scope-owned Unix file locks with deterministic release.

use std::fs::File;

/// Owns an already-acquired flock for one logical operation.
///
/// Use only for locks with a single logical owner. The owner must not hand
/// this lock to another process or derive independent logical owners from it.
/// Explicitly unlocking on drop prevents an unrelated fork-inherited file
/// description from retaining exclusion after the operation returns.
#[derive(Debug)]
#[must_use = "the lock must be held for the complete operation"]
pub struct ScopedFlock(File);

impl ScopedFlock {
    /// Take ownership immediately after successful flock acquisition.
    pub fn from_locked(file: File) -> Self {
        Self(file)
    }

    pub fn file(&self) -> &File {
        &self.0
    }

    pub fn file_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

impl Drop for ScopedFlock {
    fn drop(&mut self) {
        if let Err(error) = self.0.unlock() {
            tracing::warn!(%error, "failed to explicitly release scoped file lock");
        }
    }
}

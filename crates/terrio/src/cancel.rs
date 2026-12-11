//! Cooperative cancellation for long-running raster reads and warps.
//!
//! [`CancelToken`] is a thread-safe, one-shot flag backed by an atomic boolean.
//! [`Cancellation`] combines zero or more tokens with an optional monotonic deadline
//! so inner loops can check for cancellation without acquiring locks or callbacks.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::time::{Duration, Instant};

use crate::{Error, Result};

/// A thread-safe, one-shot cancellation flag.
///
/// Cloning a token shares the same underlying state: calling [`CancelToken::cancel`]
/// on any clone makes [`CancelToken::is_cancelled`] return `true` on every clone.
///
/// ```
/// use terrio::CancelToken;
///
/// let token = CancelToken::new();
/// let worker = token.clone();
/// assert!(!worker.is_cancelled());
/// token.cancel();
/// assert!(worker.is_cancelled());
/// ```
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    /// Creates an active (uncancelled) token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the token as cancelled. Idempotent and safe to call from any thread.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
    }

    /// Returns whether [`CancelToken::cancel`] has been called on this token or a clone.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }

    /// Returns `Err(Error::Cancelled)` when this token is cancelled.
    #[inline]
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() { Err(Error::Cancelled) } else { Ok(()) }
    }
}

/// Cooperative cancellation state combining zero or more [`CancelToken`]s and an optional
/// monotonic deadline.
#[derive(Clone, Debug, Default)]
pub struct Cancellation {
    tokens: Vec<CancelToken>,
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    deadline: Option<Instant>,
    expired: bool,
}

impl Cancellation {
    /// Creates an empty cancellation state that never cancels.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a cancellation state that is already cancelled.
    pub fn cancelled() -> Self {
        Self { expired: true, ..Self::default() }
    }

    /// Creates a cancellation state watching a single [`CancelToken`].
    pub fn from_token(token: CancelToken) -> Self {
        Self { tokens: vec![token], ..Self::default() }
    }

    /// Creates a cancellation state watching `tokens` and an optional monotonic `deadline`.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub fn with_tokens_and_deadline(tokens: Vec<CancelToken>, deadline: Option<Instant>, expired: bool) -> Self {
        Self { tokens, deadline, expired }
    }

    /// Creates a cancellation state watching `tokens` (bare `wasm32-unknown-unknown` has no
    /// monotonic `Instant::now()`).
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    pub fn with_tokens(tokens: Vec<CancelToken>, expired: bool) -> Self {
        Self { tokens, expired }
    }

    /// Creates a cancellation state that cancels once `deadline` is reached.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub fn from_deadline(deadline: Instant) -> Self {
        Self { deadline: Some(deadline), ..Self::default() }
    }

    /// Creates a cancellation state that cancels after `timeout` elapses from now.
    ///
    /// A zero duration cancels immediately; a duration that overflows [`Instant`] leaves
    /// the deadline unset.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub fn from_timeout(timeout: Duration) -> Self {
        if timeout.is_zero() {
            return Self::cancelled();
        }
        Self { deadline: Instant::now().checked_add(timeout), ..Self::default() }
    }

    /// Adds a token to this cancellation state.
    pub fn push_token(&mut self, token: CancelToken) {
        self.tokens.push(token);
    }

    /// Returns whether this cancellation state has no tokens, no deadline, and is not expired.
    #[inline]
    pub fn is_empty(&self) -> bool {
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        let has_deadline = self.deadline.is_some();
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        let has_deadline = false;
        !self.expired && !has_deadline && self.tokens.is_empty()
    }

    /// Returns whether any watched token is cancelled or the deadline has elapsed.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        if self.expired {
            return true;
        }
        for token in &self.tokens {
            if token.is_cancelled() {
                return true;
            }
        }
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        if let Some(deadline) = self.deadline
            && Instant::now() >= deadline
        {
            return true;
        }
        false
    }

    /// Returns `Err(Error::Cancelled)` when cancelled or past its deadline.
    #[inline]
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() { Err(Error::Cancelled) } else { Ok(()) }
    }
}

impl From<CancelToken> for Cancellation {
    fn from(token: CancelToken) -> Self {
        Self::from_token(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_is_shared_and_one_shot() {
        let token = CancelToken::new();
        let clone = token.clone();
        assert!(!token.is_cancelled());
        assert!(clone.check().is_ok());
        token.cancel();
        assert!(token.is_cancelled());
        assert!(clone.is_cancelled());
        assert!(matches!(clone.check(), Err(Error::Cancelled)));
        // Idempotent second cancel.
        token.cancel();
        assert!(clone.is_cancelled());
    }

    #[test]
    fn cancellation_combines_tokens_and_deadline() {
        let a = CancelToken::new();
        let b = CancelToken::new();
        let mut cancel = Cancellation::from_token(a.clone());
        cancel.push_token(b.clone());
        assert!(!cancel.is_empty());
        assert!(!cancel.is_cancelled());
        b.cancel();
        assert!(cancel.is_cancelled());
        assert!(matches!(cancel.check(), Err(Error::Cancelled)));

        let immediate = Cancellation::from_timeout(Duration::ZERO);
        assert!(immediate.is_cancelled());

        let past = Instant::now().checked_sub(Duration::from_millis(1)).unwrap_or_else(Instant::now);
        assert!(Cancellation::from_deadline(past).is_cancelled());

        let future = Cancellation::from_timeout(Duration::from_secs(60));
        assert!(!future.is_cancelled());
    }
}

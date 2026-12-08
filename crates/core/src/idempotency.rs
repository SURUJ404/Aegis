//! Idempotency keys for order and cancel commands.
//!
//! Command ingress (HTTP, gateway, retries) may deliver the same logical
//! request more than once. This store makes the first delivery authoritative:
//! duplicate deliveries observe the in-flight state or the completed result
//! instead of executing again.
//!
//! The store is deliberately small and backend-agnostic. It does not persist;
//! durable storage can wrap the same states when the paper API lands.

use std::collections::HashMap;

use parking_lot::RwLock;

/// A non-empty idempotency key. Empty keys are rejected so a missing header can
/// never silently collapse unrelated commands.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    pub fn new(value: impl Into<String>) -> Result<Self, IdempotencyError> {
        let value = value.into();
        if value.trim().is_empty() {
            return Err(IdempotencyError::EmptyKey);
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdempotencyError {
    #[error("idempotency key must not be empty")]
    EmptyKey,
    #[error("no in-flight command for this key")]
    NotInFlight,
}

/// Outcome of trying to claim a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdempotencyOutcome {
    /// The caller owns the command and must complete or abort it.
    First,
    /// Another delivery is already executing; do not execute again.
    InFlight,
    /// The command already completed; return this stored result verbatim.
    Replay(String),
}

#[derive(Debug, Clone)]
enum Entry {
    InFlight,
    Completed(String),
}

/// In-memory idempotency registry.
#[derive(Debug, Default)]
pub struct IdempotencyStore {
    entries: RwLock<HashMap<String, Entry>>,
}

impl IdempotencyStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attempt to claim a key. `First` grants execution rights.
    pub fn begin(&self, key: &IdempotencyKey) -> IdempotencyOutcome {
        let mut entries = self.entries.write();
        match entries.get(key.as_str()) {
            Some(Entry::InFlight) => IdempotencyOutcome::InFlight,
            Some(Entry::Completed(result)) => IdempotencyOutcome::Replay(result.clone()),
            None => {
                entries.insert(key.as_str().to_string(), Entry::InFlight);
                IdempotencyOutcome::First
            }
        }
    }

    /// Record a successful result. Re-completing is harmless and keeps the
    /// first result, matching at-least-once delivery semantics.
    pub fn complete(&self, key: &IdempotencyKey, result: impl Into<String>) {
        let mut entries = self.entries.write();
        match entries.get(key.as_str()) {
            Some(Entry::Completed(_)) => {}
            Some(Entry::InFlight) | None => {
                entries.insert(key.as_str().to_string(), Entry::Completed(result.into()));
            }
        }
    }

    /// Release a claimed key after a failure so the client may retry.
    pub fn abort(&self, key: &IdempotencyKey) -> Result<(), IdempotencyError> {
        let mut entries = self.entries.write();
        match entries.get(key.as_str()) {
            Some(Entry::InFlight) => {
                entries.remove(key.as_str());
                Ok(())
            }
            Some(Entry::Completed(_)) => Err(IdempotencyError::NotInFlight),
            None => Err(IdempotencyError::NotInFlight),
        }
    }

    /// True when the key has completed at least once.
    pub fn is_completed(&self, key: &IdempotencyKey) -> bool {
        matches!(
            self.entries.read().get(key.as_str()),
            Some(Entry::Completed(_))
        )
    }

    pub fn len(&self) -> usize {
        self.entries.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.read().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(value: &str) -> IdempotencyKey {
        IdempotencyKey::new(value).unwrap()
    }

    #[test]
    fn empty_key_is_rejected() {
        assert_eq!(IdempotencyKey::new("  "), Err(IdempotencyError::EmptyKey));
    }

    #[test]
    fn first_claim_wins_and_duplicates_do_not_execute() {
        let store = IdempotencyStore::new();
        let k = key("order-1");
        assert_eq!(store.begin(&k), IdempotencyOutcome::First);
        assert_eq!(store.begin(&k), IdempotencyOutcome::InFlight);
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn completed_result_is_replayed() {
        let store = IdempotencyStore::new();
        let k = key("order-2");
        assert_eq!(store.begin(&k), IdempotencyOutcome::First);
        store.complete(&k, "accepted:abc");
        assert!(store.is_completed(&k));
        assert_eq!(
            store.begin(&k),
            IdempotencyOutcome::Replay("accepted:abc".into())
        );
    }

    #[test]
    fn abort_allows_retry() {
        let store = IdempotencyStore::new();
        let k = key("cancel-1");
        assert_eq!(store.begin(&k), IdempotencyOutcome::First);
        store.abort(&k).unwrap();
        assert!(store.is_empty());
        assert_eq!(store.begin(&k), IdempotencyOutcome::First);
    }

    #[test]
    fn duplicate_complete_keeps_first_result() {
        let store = IdempotencyStore::new();
        let k = key("order-3");
        store.begin(&k);
        store.complete(&k, "first");
        store.complete(&k, "second");
        assert_eq!(store.begin(&k), IdempotencyOutcome::Replay("first".into()));
    }
}

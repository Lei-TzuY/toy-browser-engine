//! Renderer-side abstraction for Broker-mediated Web Storage (`localStorage`
//! and `sessionStorage`).
//!
//! When installed on a [`super::interp::JsRuntime`], every `localStorage` and
//! `sessionStorage` access routes through this trait instead of touching an
//! in-process `Vec<(String, String)>`. Error variants are intentionally closed
//! so zero Broker internal paths, foreign origins, or error strings reach JS.

/// Web Storage area selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageArea {
    Local,
    Session,
}

/// Sanitized error returned by a [`StorageBridge`] implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageBridgeError {
    SecurityError,
    QuotaExceeded,
}

/// Synchronous bridge used by the JS runtime to access Broker-owned storage.
pub trait StorageBridge {
    /// Verify whether the current document origin is allowed to access `area`.
    fn check_access(&self, area: StorageArea) -> Result<(), StorageBridgeError>;

    /// Return the value for `key`, or `None` if absent.
    fn get_item(&self, area: StorageArea, key: &str) -> Result<Option<String>, StorageBridgeError>;

    /// Store `(key, value)` atomically, failing with `QuotaExceeded` on limit.
    fn set_item(&self, area: StorageArea, key: &str, value: &str)
        -> Result<(), StorageBridgeError>;

    /// Remove `key` if present.
    fn remove_item(&self, area: StorageArea, key: &str) -> Result<(), StorageBridgeError>;

    /// Remove every entry in `area` for the current partition.
    fn clear(&self, area: StorageArea) -> Result<(), StorageBridgeError>;

    /// Return the key at insertion-order `index`, or `None` if out of bounds.
    fn key(&self, area: StorageArea, index: u32) -> Result<Option<String>, StorageBridgeError>;

    /// Return the number of entries currently stored in `area`.
    fn length(&self, area: StorageArea) -> Result<u32, StorageBridgeError>;
}

//! Lightweight per-account disk cache for instant startup and account switching.
//!
//! Each signed-in account stores its newest cached messages (headers, flags,
//! and any already-fetched bodies) in the OS cache directory. Writes happen on
//! a background thread and coalesce rapid updates so the UI never blocks on disk I/O.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Sender, channel};

use serde::{Deserialize, Serialize};

use crate::model::Message;

const CACHE_VERSION: u32 = 1;
/// Cap how many messages are persisted per account so startup deserialization
/// stays in the single-digit millisecond range.
const MAX_CACHED_MESSAGES: usize = 500;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AccountCache {
    pub version: u32,
    pub account: String,
    pub uid_validity: Option<u32>,
    pub total: usize,
    pub messages: Vec<Message>,
}

impl AccountCache {
    pub fn new(account: String, uid_validity: Option<u32>, total: usize, mut messages: Vec<Message>) -> Self {
        messages.sort_by_key(|m| std::cmp::Reverse(m.date));
        messages.truncate(MAX_CACHED_MESSAGES);
        Self {
            version: CACHE_VERSION,
            account,
            uid_validity,
            total,
            messages,
        }
    }
}

fn cache_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", "gatekeep").map(|d| d.cache_dir().to_path_buf())
}

/// Deterministic 64-bit FNV-1a hash of the lowercased email for safe filenames.
fn account_hash(email: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in email.trim().bytes() {
        hash ^= u64::from(b.to_ascii_lowercase());
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn cache_path(email: &str) -> Option<PathBuf> {
    cache_dir().map(|d| d.join(format!("inbox_{:016x}.json", account_hash(email))))
}

/// Load a cached inbox for `email`, or `None` if missing, corrupt, or outdated.
pub fn load_account(email: &str) -> Option<AccountCache> {
    let path = cache_path(email)?;
    let bytes = std::fs::read(&path).ok()?;
    let mut cache: AccountCache = serde_json::from_slice(&bytes).ok()?;
    if cache.version != CACHE_VERSION || !cache.account.eq_ignore_ascii_case(email) {
        return None;
    }
    // Download HTML bodies again when they were converted by an older version,
    // or flattened to text before formatted bodies existed.
    for m in &mut cache.messages {
        let outdated = match &m.rich {
            Some(rich) => rich.format < crate::body::FORMAT,
            None => m.body_part.as_ref().is_some_and(|p| p.is_html),
        };
        if m.body_loaded && outdated {
            m.body_loaded = false;
        }
    }
    Some(cache)
}

/// Write an account cache atomically to disk.
fn save_account_sync(cache: &AccountCache) {
    let Some(path) = cache_path(&cache.account) else { return };
    if let Some(dir) = path.parent()
        && let Err(e) = std::fs::create_dir_all(dir)
    {
        log::debug!("could not create cache dir: {e}");
        return;
    }
    let Ok(bytes) = serde_json::to_vec(cache) else { return };
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, bytes) {
        log::debug!("could not write cache file: {e}");
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        log::debug!("could not rename cache file: {e}");
    }
}

/// Delete the cached inbox for a signed-out account.
pub fn remove_account(email: &str) {
    if let Some(path) = cache_path(email) {
        let _ = std::fs::remove_file(path);
    }
}

enum CacheOp {
    Save(AccountCache),
    Remove(String),
}

/// Background writer that coalesces rapid saves per account.
pub struct CacheWriter {
    tx: Sender<CacheOp>,
}

impl CacheWriter {
    pub fn spawn() -> Self {
        let (tx, rx) = channel::<CacheOp>();
        std::thread::Builder::new()
            .name("gatekeep-cache".into())
            .spawn(move || {
                while let Ok(first) = rx.recv() {
                    // Drain any queued ops and coalesce multiple saves for the same account.
                    let mut pending_saves: HashMap<String, AccountCache> = HashMap::new();
                    let mut pending_removes: Vec<String> = Vec::new();
                    let mut apply = |op: CacheOp| match op {
                        CacheOp::Save(c) => {
                            let key = c.account.to_lowercase();
                            pending_removes.retain(|r| r != &key);
                            pending_saves.insert(key, c);
                        }
                        CacheOp::Remove(email) => {
                            let key = email.to_lowercase();
                            pending_saves.remove(&key);
                            if !pending_removes.contains(&key) {
                                pending_removes.push(key);
                            }
                        }
                    };
                    apply(first);
                    while let Ok(op) = rx.try_recv() {
                        apply(op);
                    }
                    for email in pending_removes {
                        remove_account(&email);
                    }
                    for (_, cache) in pending_saves {
                        save_account_sync(&cache);
                    }
                }
            })
            .expect("spawn cache writer thread");
        Self { tx }
    }

    pub fn save(&self, cache: AccountCache) {
        let _ = self.tx.send(CacheOp::Save(cache));
    }

    pub fn remove(&self, email: String) {
        let _ = self.tx.send(CacheOp::Remove(email));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_hash_is_case_insensitive_and_stable() {
        assert_eq!(account_hash("Me@Gmail.com"), account_hash("me@gmail.com"));
        assert_ne!(account_hash("a@gmail.com"), account_hash("b@gmail.com"));
    }

    #[test]
    fn cache_roundtrips_through_json() {
        let msg = Message {
            account: "me@gmail.com".into(),
            uid: 42,
            message_id: "id@x.com".into(),
            from: None,
            to: vec![],
            cc: vec![],
            subject: "Hi".into(),
            snippet: "Hello".into(),
            body: "Hello world".into(),
            date: None,
            unread: true,
            size: 123,
            body_loaded: true,
            body_part: None,
            rich: None,
        };
        let cache = AccountCache::new("me@gmail.com".into(), Some(99), 10, vec![msg]);
        let bytes = serde_json::to_vec(&cache).unwrap();
        let back: AccountCache = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(back.version, CACHE_VERSION);
        assert_eq!(back.uid_validity, Some(99));
        assert_eq!(back.total, 10);
        assert_eq!(back.messages.len(), 1);
        assert_eq!(back.messages[0].uid, 42);
        assert!(back.messages[0].body_loaded);
    }
}

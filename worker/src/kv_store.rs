use std::{cell::RefCell, collections::HashMap};

use linkup::{SessionError, StringStore};
use worker::kv::KvStore;

/// How long an isolate reuses a session read from KV, found or not.
///
/// KV already serves reads from a per-location cache that can lag a write by
/// 60 seconds, so this adds little staleness, while sparing the 2-3 sequential
/// KV reads that every proxied request otherwise makes to resolve its session.
const CACHE_TTL_MILLIS: u64 = 10_000;

/// Lookups use names taken from request headers, so cap the entries an
/// isolate keeps.
const CACHE_MAX_ENTRIES: usize = 1_000;

thread_local! {
    static CACHE: RefCell<HashMap<String, CachedValue>> = RefCell::new(HashMap::new());
}

struct CachedValue {
    value: Option<String>,
    expires_at: u64,
}

#[derive(Clone)]
pub struct CfWorkerStringStore {
    kv: KvStore,
}

impl CfWorkerStringStore {
    pub fn new(kv: KvStore) -> Self {
        Self { kv }
    }
}

impl StringStore for CfWorkerStringStore {
    async fn get(&self, key: &str) -> Result<Option<String>, SessionError> {
        if let Some(value) = cached(key) {
            return Ok(value);
        }

        match self.kv.get(key).text().await {
            Ok(v) => {
                cache(key, v.clone());
                Ok(v)
            }
            Err(e) => Err(SessionError::GetError(e.to_string())),
        }
    }

    async fn exists(&self, key: &str) -> Result<bool, SessionError> {
        let value = match self.kv.get(key).text().await {
            Ok(v) => Ok(v),
            Err(e) => return Err(SessionError::GetError(e.to_string())),
        }?;

        match value {
            Some(_) => Ok(true),
            _ => Ok(false),
        }
    }

    async fn put(&self, key: &str, value: &str) -> Result<(), SessionError> {
        let mut put = match self.kv.put(key, value) {
            Ok(p) => p,
            Err(e) => return Err(SessionError::PutError(e.to_string())),
        };

        // Default to expiring sessions after 7 days of inactivity
        put = put.expiration_ttl(60 * 60 * 24 * 7);

        put.execute()
            .await
            .map_err(|e| SessionError::PutError(e.to_string()))?;

        cache(key, Some(value.to_string()));
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<(), SessionError> {
        self.kv
            .delete(key)
            .await
            .map_err(|e| SessionError::DeleteError(e.to_string()))?;

        cache(key, None);
        Ok(())
    }

    // TODO(@augustoccesar)[2026-04-29]: Currently there is no reason to be able to list
    //  on the worker. So choosing to have it as not implemented for now.
    async fn list(&self) -> Result<Vec<(String, String)>, SessionError> {
        Err(SessionError::ListError("Not implemented".to_string()))
    }
}

fn cached(key: &str) -> Option<Option<String>> {
    let now = worker::Date::now().as_millis();

    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        match cache.get(key) {
            Some(entry) if entry.expires_at > now => Some(entry.value.clone()),
            Some(_) => {
                cache.remove(key);
                None
            }
            None => None,
        }
    })
}

fn cache(key: &str, value: Option<String>) {
    let now = worker::Date::now().as_millis();

    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= CACHE_MAX_ENTRIES {
            cache.retain(|_, entry| entry.expires_at > now);
            if cache.len() >= CACHE_MAX_ENTRIES {
                cache.clear();
            }
        }

        cache.insert(
            key.to_string(),
            CachedValue {
                value,
                expires_at: now + CACHE_TTL_MILLIS,
            },
        );
    });
}

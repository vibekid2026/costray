use std::num::NonZeroUsize;
use std::sync::{Mutex, OnceLock};

use lru::LruCache;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tiktoken_rs::CoreBPE;

const DEFAULT_CACHE_CAP: usize = 500_000;

fn shared_bpe() -> &'static CoreBPE {
    static BPE: OnceLock<CoreBPE> = OnceLock::new();
    BPE.get_or_init(|| tiktoken_rs::o200k_base().expect("o200k_base tokenizer loads"))
}

pub struct TokenCounter {
    cache: Mutex<LruCache<[u8; 32], u64>>,
}

impl Default for TokenCounter {
    fn default() -> Self {
        Self::new()
    }
}

impl TokenCounter {
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CACHE_CAP)
    }

    pub fn with_capacity(cap: usize) -> Self {
        let cap = NonZeroUsize::new(cap.max(1)).expect("non-zero capacity");
        Self {
            cache: Mutex::new(LruCache::new(cap)),
        }
    }

    pub fn warm(&self) {
        let _ = shared_bpe();
    }

    pub fn count_str(&self, text: &str) -> u64 {
        if text.is_empty() {
            return 0;
        }
        let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
        if let Ok(mut guard) = self.cache.lock() {
            if let Some(&hit) = guard.get(&digest) {
                return hit;
            }
        }
        let count = shared_bpe().encode_with_special_tokens(text).len() as u64;
        if let Ok(mut guard) = self.cache.lock() {
            guard.put(digest, count);
        }
        count
    }

    pub fn count_json(&self, value: &Value) -> u64 {
        match value {
            Value::Null => 0,
            Value::String(s) => self.count_str(s),
            other => {
                let s = serde_json::to_string(other).unwrap_or_default();
                self.count_str(&s)
            }
        }
    }

    pub fn cache_len(&self) -> usize {
        self.cache.lock().map(|g| g.len()).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_o200k_counts_and_lru_cache() {
        let tc = TokenCounter::with_capacity(4);
        assert_eq!(tc.count_str(""), 0);

        let a = tc.count_str("Hello, world! This is costray in Rust.");
        assert!(a > 0);
        assert_eq!(tc.count_str("Hello, world! This is costray in Rust."), a);
        assert_eq!(tc.cache_len(), 1);

        let vn = tc.count_str("Xin chào Việt Nam 🚀 kiểm tra đa byte UTF-8");
        assert!(vn > 0);

        let j = tc.count_json(&json!({"name": "Read", "input": {"path": "/etc/hosts"}}));
        assert!(j > 0);

        for i in 0..10 {
            let _ = tc.count_str(&format!("unique payload number {i}"));
        }
        assert!(tc.cache_len() <= 4);
    }
}

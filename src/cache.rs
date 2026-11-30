use crate::config::{Config, environment};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub fn hash(value: &Value) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(value).expect("JSON value"))
    )
}
pub fn cacheable(method: &str) -> bool {
    matches!(
        method,
        "initialize"
            | "server/discover"
            | "tools/list"
            | "resources/list"
            | "resources/templates/list"
    )
}
pub fn discovery(method: &str) -> bool {
    cacheable(method) || method == "prompts/list"
}
pub struct Cache {
    root: PathBuf,
    ttl: Duration,
    alive: Option<File>,
}
impl Cache {
    pub fn new(config: &Config) -> Self {
        let command: Vec<_> = config.command.iter().map(|s| s.to_string_lossy()).collect();
        // Never persist raw environment variables or command arguments.
        let identity = json!({"format":1,"command":command,"env":environment(),"cwd":std::env::current_dir().ok()});
        Self::open(config.cache_dir.join(hash(&identity)), config.ttl)
    }
    fn open(root: PathBuf, ttl: Duration) -> Self {
        let alive = if ttl.is_zero() {
            None
        } else {
            match Self::join(&root) {
                Ok(file) => Some(file),
                Err(error) => {
                    eprintln!("mcp-lazy: cache coordination failed; bypassing cache: {error}");
                    None
                }
            }
        };
        Self { root, ttl, alive }
    }
    fn join(root: &std::path::Path) -> std::io::Result<File> {
        fs::create_dir_all(root)?;
        let open = |name| {
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(root.join(name))
        };
        let startup = open("startup.lock")?;
        startup.lock()?;
        let alive = open("alive.lock")?;
        match alive.try_lock() {
            Ok(()) => {
                for entry in fs::read_dir(root)? {
                    let path = entry?.path();
                    if path
                        .extension()
                        .is_some_and(|extension| extension == "json")
                    {
                        fs::remove_file(path)?;
                    }
                }
                alive.unlock()?;
            }
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Err(error),
        }
        // Startup serialization closes the gap between exclusive and shared ownership.
        alive.lock_shared()?;
        Ok(alive)
    }
    pub fn key(method: &str, params: &Value, initialize: &Value) -> String {
        format!(
            "{}-{}",
            method.replace('/', "_"),
            hash(&json!([params, initialize]))
        )
    }
    pub fn get(&self, key: &str) -> Option<Value> {
        self.alive.as_ref()?;
        let data = fs::read(self.root.join(format!("{key}.json"))).ok()?;
        let entry: Value = serde_json::from_slice(&data).ok()?;
        let age = now().checked_sub(entry["writtenMs"].as_u64()?)?;
        if age >= self.ttl.as_millis() as u64 {
            return None;
        }
        entry.get("result").cloned()
    }
    // A nonblocking per-response lock; dropping the file also handles process crashes.
    pub fn try_fill(&self, key: &str) -> std::io::Result<Option<File>> {
        if self.alive.is_none() {
            return Err(std::io::Error::other("cache unavailable"));
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.root.join(format!("{key}.fill.lock")))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
    pub fn put(&self, key: &str, result: &Value) {
        if self.alive.is_none() {
            return;
        }
        let save = || -> std::io::Result<()> {
            fs::create_dir_all(&self.root)?;
            let file = self.root.join(format!("{key}.json"));
            let temporary = self.root.join(format!("{key}.{}.part", std::process::id()));
            fs::write(
                &temporary,
                serde_json::to_vec(&json!({"writtenMs":now(),"result":result}))?,
            )?;
            let result = fs::rename(&temporary, file);
            if result.is_err() {
                let _ = fs::remove_file(temporary);
            }
            result
        };
        if save().is_err() {
            eprintln!("mcp-lazy: cache write failed (continuing without cache)");
        }
    }
    pub fn invalidate(&self, prefixes: &[&str]) {
        if let Ok(files) = fs::read_dir(&self.root) {
            for file in files.flatten() {
                if file.path().extension().is_some_and(|ext| ext == "json")
                    && prefixes
                        .iter()
                        .any(|prefix| file.file_name().to_string_lossy().starts_with(prefix))
                {
                    let _ = fs::remove_file(file.path());
                }
            }
        }
    }
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keys_distinguish_pages_and_negotiation_but_not_object_order() {
        assert_eq!(hash(&json!({"a":1,"b":2})), hash(&json!({"b":2,"a":1})));
        assert_ne!(
            Cache::key("tools/list", &json!({}), &json!({})),
            Cache::key("tools/list", &json!({"cursor":"next"}), &json!({}))
        );
        assert_ne!(
            Cache::key("initialize", &json!({}), &json!({"capabilities":{}})),
            Cache::key(
                "initialize",
                &json!({}),
                &json!({"capabilities":{"roots":{}}})
            )
        );
    }
}

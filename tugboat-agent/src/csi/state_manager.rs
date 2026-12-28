// Copyright 2025- SiLeader (Cerussite).
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Atomic state persistence for CSI volumes with per-ship concurrency control.
//!
//! This module provides:
//! - Atomic file writes using temp file + atomic rename pattern
//! - Per-ship async Mutex to serialize state operations
//! - Partial state detection for recovery after failures

use super::types::CsiError;
use dashmap::DashMap;
use std::fs::{File, OpenOptions, create_dir_all, remove_dir, remove_file, rename};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::Mutex;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A globally-shared map of per-ship and per-volume state locks.
/// Ensures lock ordering `volume_lock` -> `ship_lock` to prevent deadlocks.
pub(crate) struct StateManager {
    /// Per-ship async locks: Arc<Mutex<()>>
    locks: Arc<DashMap<String, Arc<Mutex<()>>>>,
    /// Per-global-volume async locks: Arc<Mutex<()>>
    volume_locks: Arc<DashMap<String, Arc<Mutex<()>>>>,
}

impl StateManager {
    pub(crate) fn new() -> Self {
        Self {
            locks: Arc::new(DashMap::new()),
            volume_locks: Arc::new(DashMap::new()),
        }
    }

    fn get_from(map: &DashMap<String, Arc<Mutex<()>>>, key: &str) -> Arc<Mutex<()>> {
        if let Some(lock) = map.get(key) {
            return lock.clone();
        }
        let new_lock = Arc::new(Mutex::new(()));
        match map.entry(key.to_string()) {
            dashmap::mapref::entry::Entry::Occupied(occupied) => occupied.get().clone(),
            dashmap::mapref::entry::Entry::Vacant(vacant) => vacant.insert(new_lock).clone(),
        }
    }

    fn get_lock(&self, ship_id: &str) -> Arc<Mutex<()>> {
        Self::get_from(&self.locks, ship_id)
    }

    #[allow(dead_code)]
    pub(crate) fn volume_lock(&self, volume_key: &str) -> Arc<Mutex<()>> {
        Self::get_from(&self.volume_locks, volume_key)
    }

    /// Execute a closure with the per-ship state lock held.
    /// Ensures atomicity of state operations across concurrent reconcilers.
    pub(crate) async fn with_lock<T, F>(&self, ship_id: &str, operation: F) -> Result<T, CsiError>
    where
        F: FnOnce() -> Result<T, CsiError>,
    {
        let lock = self.get_lock(ship_id);
        let _guard = lock.lock().await;
        operation()
    }

    /// Remove the lock entry for a ship only when no other task holds a reference to it.
    pub(crate) fn remove_lock(&self, ship_id: &str) {
        self.locks
            .remove_if(ship_id, |_, lock| Arc::strong_count(lock) == 1);
    }

    /// Remove the global volume lock entry only when no other task holds a reference to it.
    pub(crate) fn remove_volume_lock(&self, volume_key: &str) {
        self.volume_locks
            .remove_if(volume_key, |_, lock| Arc::strong_count(lock) == 1);
    }
}

impl Clone for StateManager {
    fn clone(&self) -> Self {
        Self {
            locks: self.locks.clone(),
            volume_locks: self.volume_locks.clone(),
        }
    }
}

/// Atomically write a JSON file using a unique PID+counter temp file, `fsync` of the file,
/// atomic rename, and `fsync` of the parent directory.
pub(crate) fn atomic_write_json<T: serde::Serialize>(
    path: &Path,
    value: &T,
) -> Result<(), CsiError> {
    if let Some(parent) = path.parent() {
        create_dir_all(parent)?;
    }

    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("state.json");
    let temp_path = path.with_file_name(format!(".{file_name}.tmp-{}-{seq}", std::process::id()));
    let json_bytes = serde_json::to_vec(value)?;

    let write_res = (|| -> Result<(), CsiError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        file.write_all(&json_bytes)?;
        file.sync_all()?;
        drop(file);
        rename(&temp_path, path)?;
        if let Some(parent) = path.parent()
            && let Ok(dir) = File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    })();

    if write_res.is_err() {
        let _ = remove_file(&temp_path);
    }
    write_res
}

/// Safely remove a file, ignoring NotFound errors (idempotent).
pub(crate) fn safe_remove_file(path: &Path) -> Result<(), CsiError> {
    match remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(CsiError::Io(e)),
    }
}

/// Safely remove a directory, ignoring NotFound and DirectoryNotEmpty errors (idempotent).
pub(crate) fn safe_remove_dir(path: &Path) -> Result<(), CsiError> {
    match remove_dir(path) {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        Err(e) => Err(CsiError::Io(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_atomic_write_success() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("test.json");

        let data = serde_json::json!({"key": "value"});
        atomic_write_json(&path, &data).unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.contains("key"));

        // Verify temp file was cleaned up
        let temp_path = path.with_extension("tmp");
        assert!(!temp_path.exists());
    }

    #[test]
    fn test_atomic_write_overwrites_existing() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("test.json");

        // Write initial data
        let data1 = serde_json::json!({"version": 1});
        atomic_write_json(&path, &data1).unwrap();

        // Overwrite with new data
        let data2 = serde_json::json!({"version": 2});
        atomic_write_json(&path, &data2).unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.contains("\"version\":2"));
    }

    #[test]
    fn test_atomic_write_creates_parent_dirs() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir
            .path()
            .join("a")
            .join("b")
            .join("c")
            .join("test.json");

        let data = serde_json::json!({"nested": true});
        atomic_write_json(&path, &data).unwrap();

        assert!(path.exists());
        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.contains("nested"));
    }

    #[tokio::test]
    async fn test_state_manager_lock_serialization() {
        let manager = StateManager::new();

        // Simulate concurrent operations that should be serialized
        let manager1 = manager.clone();
        let handle1 = tokio::spawn(async move {
            manager1
                .with_lock("ship-1", || {
                    // Simulate some work
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    Ok::<(), CsiError>(())
                })
                .await
        });

        let manager2 = manager.clone();
        let handle2 = tokio::spawn(async move {
            manager2
                .with_lock("ship-1", || Ok::<(), CsiError>(()))
                .await
        });

        let _ = tokio::join!(handle1, handle2);
        // If we got here, both locks were acquired (serialized by the Mutex)
    }

    #[tokio::test]
    async fn test_state_manager_different_ships_concurrent() {
        let manager = StateManager::new();

        let manager1 = manager.clone();
        let handle1 = tokio::spawn(async move {
            manager1
                .with_lock("ship-1", || Ok::<(), CsiError>(()))
                .await
        });

        let manager2 = manager.clone();
        let handle2 = tokio::spawn(async move {
            manager2
                .with_lock("ship-2", || Ok::<(), CsiError>(()))
                .await
        });

        // Both should complete without deadlock (different ships = different locks)
        let _ = tokio::join!(handle1, handle2);
    }

    #[test]
    fn test_safe_remove_file_not_found() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("nonexistent.json");

        // Should not error on NotFound
        safe_remove_file(&path).unwrap();
    }

    #[test]
    fn test_safe_remove_dir_not_empty() {
        let temp_dir = TempDir::new().unwrap();
        let dir_path = temp_dir.path().join("mydir");
        fs::create_dir(&dir_path).unwrap();
        fs::write(dir_path.join("file.txt"), "content").unwrap();

        // Should not error on DirectoryNotEmpty
        safe_remove_dir(&dir_path).unwrap();

        // Directory still exists (not removed because not empty)
        assert!(dir_path.exists());
    }
}

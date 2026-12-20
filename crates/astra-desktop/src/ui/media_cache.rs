use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use hex::encode as hex_encode;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};

const DEFAULT_MAX_BYTES: u64 = 128 * 1024 * 1024;
const DEFAULT_MAX_FILES: usize = 600;

/// Persistent bounded LRU disk cache for **non-E2EE** media previews and attachments.
///
/// SECURITY: Callers MUST NEVER pass E2EE-decrypted (`is_e2ee == true`) plaintext to this cache.
pub struct DiskMediaCache {
    root_dir: PathBuf,
    max_bytes: u64,
    max_files: usize,
    io_lock: Mutex<()>,
    tmp_seq: AtomicU64,
}

impl DiskMediaCache {
    pub fn new(root_dir: PathBuf) -> Self {
        Self::with_limits(root_dir, DEFAULT_MAX_BYTES, DEFAULT_MAX_FILES)
    }

    pub fn with_limits(root_dir: PathBuf, max_bytes: u64, max_files: usize) -> Self {
        Self {
            root_dir,
            max_bytes: max_bytes.max(1024),
            max_files: max_files.max(1),
            io_lock: Mutex::new(()),
            tmp_seq: AtomicU64::new(1),
        }
    }

    pub fn cache_key_hash(rel_path: &str, preview: bool) -> String {
        let mut hasher = Sha256::new();
        hasher.update(rel_path.as_bytes());
        hasher.update(if preview {
            b"|preview=1"
        } else {
            b"|preview=0"
        });
        hex_encode(hasher.finalize())
    }

    fn bin_path(&self, hash: &str) -> PathBuf {
        self.root_dir.join(format!("{hash}.bin"))
    }

    /// Reads cached payload and refreshes mtime best-effort to maintain LRU order.
    pub fn get(&self, rel_path: &str, preview: bool) -> Option<Vec<u8>> {
        if rel_path.trim().is_empty() {
            return None;
        }
        let hash = Self::cache_key_hash(rel_path, preview);
        let path = self.bin_path(&hash);
        let bytes = fs::read(&path).ok()?;
        if bytes.is_empty() {
            return None;
        }
        if let Ok(file) = OpenOptions::new().write(true).open(&path) {
            let _ = file.set_modified(SystemTime::now());
        }
        Some(bytes)
    }

    /// Atomically writes payload into cache and evicts oldest `.bin` entries by mtime when over budget.
    pub fn put(&self, rel_path: &str, preview: bool, bytes: &[u8]) {
        if rel_path.trim().is_empty() || bytes.is_empty() {
            return;
        }
        let payload_len = bytes.len() as u64;
        if payload_len > self.max_bytes {
            return;
        }
        if fs::create_dir_all(&self.root_dir).is_err() {
            return;
        }

        let hash = Self::cache_key_hash(rel_path, preview);
        let seq = self.tmp_seq.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self
            .root_dir
            .join(format!("{hash}.{}.{seq}.tmp", std::process::id()));
        if fs::write(&tmp_path, bytes).is_err() {
            let _ = fs::remove_file(&tmp_path);
            return;
        }

        let dest = self.bin_path(&hash);
        let _guard = self.io_lock.lock();
        if fs::rename(&tmp_path, &dest).is_err() {
            let _ = fs::remove_file(&dest);
            if fs::rename(&tmp_path, &dest).is_err() {
                let _ = fs::remove_file(&tmp_path);
                return;
            }
        }
        Self::prune_dir_locked(&self.root_dir, self.max_bytes, self.max_files);
    }

    /// Logout hygiene: deletes all cached `.bin` and `.tmp` media files on disk so accounts on the
    /// same machine do not retain another account's cached attachments/avatars/GIFs.
    pub fn clear_all(&self) {
        let _guard = self.io_lock.lock();
        let Ok(entries) = fs::read_dir(&self.root_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
            if ext == "bin" || ext == "tmp" {
                let _ = fs::remove_file(&path);
            }
        }
    }

    fn prune_dir_locked(root_dir: &Path, max_bytes: u64, max_files: usize) {
        let Ok(entries) = fs::read_dir(root_dir) else {
            return;
        };
        let now = SystemTime::now();
        let mut bins: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let mut total_bytes: u64 = 0;

        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            if ext == "tmp" {
                if let Ok(age) = now.duration_since(modified)
                    && age > Duration::from_secs(60)
                {
                    let _ = fs::remove_file(&path);
                }
                continue;
            }
            if ext != "bin" {
                continue;
            }
            let len = meta.len();
            total_bytes = total_bytes.saturating_add(len);
            bins.push((path, len, modified));
        }

        if bins.len() <= max_files && total_bytes <= max_bytes {
            return;
        }

        // Evict oldest modified files first (true LRU order).
        bins.sort_by_key(|(_, _, modified)| *modified);
        let mut remaining_files = bins.len();
        for (path, len, _) in bins {
            if remaining_files <= max_files && total_bytes <= max_bytes {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                remaining_files = remaining_files.saturating_sub(1);
                total_bytes = total_bytes.saturating_sub(len);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn temp_cache_dir(suffix: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "astra_media_cache_test_{}_{}_{}",
            std::process::id(),
            suffix,
            unique
        ))
    }

    #[test]
    fn roundtrip_separates_preview_and_full_keys() {
        let dir = temp_cache_dir("roundtrip");
        let cache = DiskMediaCache::with_limits(dir.clone(), 1024 * 1024, 32);

        let path = "/uploads/gifcache/dog.gif";
        assert_ne!(
            DiskMediaCache::cache_key_hash(path, true),
            DiskMediaCache::cache_key_hash(path, false)
        );
        assert!(cache.get(path, true).is_none());

        cache.put(path, true, b"RIFF0000WEBPVP8X");
        cache.put(path, false, b"GIF89a_full_payload");

        assert_eq!(
            cache.get(path, true).as_deref(),
            Some(&b"RIFF0000WEBPVP8X"[..])
        );
        assert_eq!(
            cache.get(path, false).as_deref(),
            Some(&b"GIF89a_full_payload"[..])
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lru_eviction_respects_max_files_and_max_bytes() {
        let dir = temp_cache_dir("lru");
        // Max 2 files AND max 2048 bytes -> 3 entries of 900 bytes must evict oldest entry
        let cache = DiskMediaCache::with_limits(dir.clone(), 2048, 2);

        cache.put("/uploads/a.gif", true, &[1u8; 900]);
        thread::sleep(Duration::from_millis(20));
        cache.put("/uploads/b.gif", true, &[2u8; 900]);
        thread::sleep(Duration::from_millis(20));
        // Touch `a.gif` so `b.gif` becomes oldest LRU
        assert!(cache.get("/uploads/a.gif", true).is_some());
        thread::sleep(Duration::from_millis(20));
        cache.put("/uploads/c.gif", true, &[3u8; 900]);

        // At most 2 files remain; `c.gif` is present and at least `b.gif` was evicted under tight limits.
        assert!(cache.get("/uploads/c.gif", true).is_some());
        let a_present = cache.get("/uploads/a.gif", true).is_some();
        let b_present = cache.get("/uploads/b.gif", true).is_some();
        assert_eq!(
            usize::from(a_present) + usize::from(b_present) + 1,
            2,
            "cache should retain exactly 2 files under max_files=2"
        );
        // On filesystems with sub-second mtime resolution, touching `a` keeps `a` over `b`.
        assert!(a_present || !b_present);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_all_removes_bin_and_tmp_files() {
        let missing_dir = temp_cache_dir("clear_missing");
        let missing_cache = DiskMediaCache::new(missing_dir);
        missing_cache.clear_all();

        let dir = temp_cache_dir("clear_all");
        let cache = DiskMediaCache::with_limits(dir.clone(), 1024 * 1024, 32);
        cache.put("/uploads/gif1.gif", true, b"gif_preview_bytes");
        cache.put("/uploads/gif2.gif", false, b"gif_full_bytes");
        fs::write(dir.join("stale.tmp"), b"partial").unwrap();
        fs::write(dir.join("keep.txt"), b"unrelated").unwrap();

        cache.clear_all();

        assert!(cache.get("/uploads/gif1.gif", true).is_none());
        assert!(cache.get("/uploads/gif2.gif", false).is_none());
        assert!(!dir.join("stale.tmp").exists());
        assert!(dir.join("keep.txt").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}

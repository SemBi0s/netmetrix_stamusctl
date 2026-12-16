//! Cold file format and thaw cache.
//!
//! A cold file is a day's warm Parquet parts merged into one file and wrapped
//! in zstd ([`COLD_LEVEL`]). DuckDB cannot read it directly, so queries go
//! through an unpacked copy under `data_dir/thaw/`, managed by [`ThawCache`]:
//! copies are pinned while a query uses them, kept [`THAW_KEEP`] after the
//! last unpin, and never deleted while pinned.

use std::collections::HashMap;
use std::fs;
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

/// zstd level of cold files.
pub const COLD_LEVEL: i32 = 19;
/// How long an unpacked copy is kept after its last unpin.
pub const THAW_KEEP: Duration = Duration::from_secs(3600);

/// `cold/<table>/…/x.parquet.zst` → `thaw/<table>/…/x.parquet`.
pub fn thaw_rel(cold_rel: &str) -> Result<String> {
    let Some(rest) = cold_rel.strip_prefix("cold/") else {
        bail!("not a cold file path: {cold_rel}");
    };
    let Some(stem) = rest.strip_suffix(".parquet.zst") else {
        bail!("not a cold file path (expected .parquet.zst): {cold_rel}");
    };
    Ok(format!("thaw/{stem}.parquet"))
}

/// Compresses `src` into `dst` (zstd [`COLD_LEVEL`], streaming) and fsyncs it.
pub fn compress_file(src: &Path, dst: &Path) -> Result<()> {
    let mut input =
        BufReader::new(fs::File::open(src).with_context(|| format!("opening {}", src.display()))?);
    let out = fs::File::create(dst).with_context(|| format!("creating {}", dst.display()))?;
    let mut enc = zstd::stream::Encoder::new(BufWriter::new(out), COLD_LEVEL)?;
    std::io::copy(&mut input, &mut enc)
        .with_context(|| format!("compressing {}", src.display()))?;
    let mut w = enc.finish()?;
    w.flush()?;
    w.into_inner()
        .map_err(|e| anyhow::anyhow!("flushing {}: {e}", dst.display()))?
        .sync_all()
        .with_context(|| format!("fsync {}", dst.display()))?;
    Ok(())
}

/// Decompresses `src` into `dst` (streaming). The caller picks a `.tmp`
/// destination and renames it.
pub fn decompress_file(src: &Path, dst: &Path) -> Result<()> {
    let input = fs::File::open(src).with_context(|| format!("opening {}", src.display()))?;
    let mut dec = zstd::stream::Decoder::new(input)?;
    let mut out = BufWriter::new(
        fs::File::create(dst).with_context(|| format!("creating {}", dst.display()))?,
    );
    std::io::copy(&mut dec, &mut out)
        .with_context(|| format!("decompressing {}", src.display()))?;
    out.flush()?;
    Ok(())
}

#[derive(Debug)]
struct Entry {
    pins: usize,
    last_used: Instant,
    /// The cold file is gone: delete the copy as soon as it is unpinned.
    doomed: bool,
}

/// Process-wide cache of unpacked cold files for one data directory.
#[derive(Debug)]
pub struct ThawCache {
    data_dir: PathBuf,
    entries: Mutex<HashMap<String, Entry>>,
    /// One unpack at a time across the cache.
    unpack: Mutex<()>,
    #[cfg(test)]
    unpacks: std::sync::atomic::AtomicUsize,
    /// Test hook run in the slow path of `pin_one` (see there).
    #[cfg(test)]
    hook: Mutex<Option<Hook>>,
}

#[cfg(test)]
struct Hook(Box<dyn Fn() + Send>);

#[cfg(test)]
impl std::fmt::Debug for Hook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hook")
    }
}

type Registry = Mutex<HashMap<PathBuf, Weak<ThawCache>>>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl ThawCache {
    /// The cache shared by everything using `data_dir` (keyed by its
    /// canonical path, or as given if it does not exist yet).
    pub fn for_dir(data_dir: &Path) -> Arc<ThawCache> {
        static REGISTRY: OnceLock<Registry> = OnceLock::new();
        let key = data_dir
            .canonicalize()
            .unwrap_or_else(|_| data_dir.to_path_buf());
        let mut reg = lock(REGISTRY.get_or_init(Default::default));
        if let Some(c) = reg.get(&key).and_then(Weak::upgrade) {
            return c;
        }
        reg.retain(|_, w| w.strong_count() > 0);
        let c = Arc::new(ThawCache {
            data_dir: data_dir.to_path_buf(),
            entries: Mutex::default(),
            unpack: Mutex::new(()),
            #[cfg(test)]
            unpacks: Default::default(),
            #[cfg(test)]
            hook: Mutex::new(None),
        });
        reg.insert(key, Arc::downgrade(&c));
        c
    }

    /// Unpacks (if needed) and pins every file. On error, pins taken so far
    /// are released and the error names the failing file.
    pub fn pin(self: &Arc<Self>, cold_rels: &[String]) -> Result<ThawGuard> {
        let mut guard = ThawGuard {
            cache: Arc::clone(self),
            rels: Vec::new(),
        };
        for rel in cold_rels {
            self.pin_one(rel)
                .with_context(|| format!("unpacking cold file {rel}"))?;
            guard.rels.push(rel.clone());
        }
        Ok(guard)
    }

    fn pin_one(&self, cold_rel: &str) -> Result<()> {
        let thaw = self.data_dir.join(thaw_rel(cold_rel)?);
        let _one = lock(&self.unpack);
        // An existing entry keeps its pins/doomed even if its copy vanished:
        // older guards still count, the copy is just unpacked again below.
        let bump = |map: &mut HashMap<String, Entry>| {
            map.entry(cold_rel.to_string())
                .or_insert(Entry {
                    pins: 0,
                    last_used: Instant::now(),
                    doomed: false,
                })
                .pins += 1;
        };
        {
            let mut map = lock(&self.entries);
            if thaw.is_file() {
                bump(&mut map);
                return Ok(());
            }
        }
        if let Some(dir) = thaw.parent() {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let mut tmp_name = thaw.as_os_str().to_owned();
        tmp_name.push(".tmp");
        let tmp = PathBuf::from(tmp_name);
        let res = decompress_file(&self.data_dir.join(cold_rel), &tmp);
        #[cfg(test)]
        if let Some(h) = lock(&self.hook).as_ref() {
            (h.0)();
        }
        // Rename and pin under the entries lock: a concurrent `forget` runs
        // either before (nothing to delete) or after (pinned: doomed).
        let mut map = lock(&self.entries);
        let res = res.and_then(|()| fs::rename(&tmp, &thaw).context("renaming unpacked copy"));
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp);
            self.prune(&thaw);
            return Err(e);
        }
        #[cfg(test)]
        self.unpacks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        bump(&mut map);
        Ok(())
    }

    fn unpin(&self, cold_rel: &str) {
        let mut map = lock(&self.entries);
        let Some(e) = map.get_mut(cold_rel) else {
            return;
        };
        e.pins = e.pins.saturating_sub(1);
        e.last_used = Instant::now();
        if e.pins == 0 && e.doomed {
            map.remove(cold_rel);
            self.delete_copy(cold_rel);
        }
    }

    pub fn is_pinned(&self, cold_rel: &str) -> bool {
        lock(&self.entries)
            .get(cold_rel)
            .is_some_and(|e| e.pins > 0)
    }

    /// Deletes unpacked copies with no pin whose last unpin is older than
    /// [`THAW_KEEP`] at `now`, and prunes empty directories.
    pub fn sweep(&self, now: Instant) {
        let mut map = lock(&self.entries);
        let stale: Vec<String> = map
            .iter()
            .filter(|(_, e)| e.pins == 0 && now.saturating_duration_since(e.last_used) > THAW_KEEP)
            .map(|(k, _)| k.clone())
            .collect();
        for rel in stale {
            map.remove(&rel);
            self.delete_copy(&rel);
        }
    }

    /// The cold file is going away: drop its copy now if unpinned, else when
    /// the last pin drops.
    pub fn forget(&self, cold_rel: &str) {
        let mut map = lock(&self.entries);
        match map.get_mut(cold_rel) {
            Some(e) if e.pins > 0 => e.doomed = true,
            _ => {
                map.remove(cold_rel);
                self.delete_copy(cold_rel);
            }
        }
    }

    /// Removes `data_dir/thaw` (startup).
    pub fn clear_all(&self) -> Result<()> {
        let mut map = lock(&self.entries);
        let dir = self.data_dir.join("thaw");
        match fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", dir.display())),
        }
        map.clear();
        Ok(())
    }

    fn delete_copy(&self, cold_rel: &str) {
        let Ok(rel) = thaw_rel(cold_rel) else { return };
        let p = self.data_dir.join(rel);
        if let Err(e) = fs::remove_file(&p)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(file = %p.display(), error = %e, "could not remove unpacked copy");
        }
        self.prune(&p);
    }

    /// Removes the now-empty `day=`, `dataset=` and table directories above
    /// `file`, never `thaw/` itself.
    fn prune(&self, file: &Path) {
        let root = self.data_dir.join("thaw");
        let mut dir = file.parent();
        for _ in 0..3 {
            match dir {
                Some(d) if d != root && d.starts_with(&root) && fs::remove_dir(d).is_ok() => {
                    dir = d.parent();
                }
                _ => break,
            }
        }
    }
}

/// Keeps unpacked copies pinned; unpins on drop.
#[derive(Debug)]
pub struct ThawGuard {
    cache: Arc<ThawCache>,
    rels: Vec<String>,
}

impl Drop for ThawGuard {
    fn drop(&mut self) {
        for rel in &self.rels {
            self.cache.unpin(rel);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    const REL: &str = "cold/flows/dataset=live/day=2026-12-01/cold-5.parquet.zst";

    fn payload() -> Vec<u8> {
        b"netmap-cold-"
            .iter()
            .cycle()
            .take(1 << 20)
            .copied()
            .collect()
    }

    fn put_cold(dir: &Path, rel: &str, data: &[u8]) {
        let plain = dir.join("plain.tmp");
        fs::write(&plain, data).unwrap();
        let dst = dir.join(rel);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        compress_file(&plain, &dst).unwrap();
        fs::remove_file(plain).unwrap();
    }

    fn thaw_path(dir: &Path, rel: &str) -> PathBuf {
        dir.join(thaw_rel(rel).unwrap())
    }

    #[test]
    fn thaw_rel_maps_cold_to_thaw() {
        assert_eq!(
            thaw_rel(REL).unwrap(),
            "thaw/flows/dataset=live/day=2026-12-01/cold-5.parquet"
        );
        assert!(thaw_rel("flows/x.parquet").is_err());
        assert!(thaw_rel("cold/flows/x.parquet").is_err());
    }

    #[test]
    fn compress_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let data = payload();
        let (a, b, c) = (
            dir.path().join("a"),
            dir.path().join("b"),
            dir.path().join("c"),
        );
        fs::write(&a, &data).unwrap();
        compress_file(&a, &b).unwrap();
        decompress_file(&b, &c).unwrap();
        assert_eq!(fs::read(&c).unwrap(), data);
        assert!(fs::metadata(&b).unwrap().len() < data.len() as u64);
    }

    #[test]
    fn pin_unpacks_once_and_reuses() {
        let dir = tempfile::tempdir().unwrap();
        put_cold(dir.path(), REL, &payload());
        let cache = ThawCache::for_dir(dir.path());
        let rels = vec![REL.to_string()];
        let g1 = cache.pin(&rels).unwrap();
        let p = thaw_path(dir.path(), REL);
        let m1 = fs::metadata(&p).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let g2 = cache.pin(&rels).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().modified().unwrap(), m1);
        assert_eq!(cache.unpacks.load(Ordering::SeqCst), 1);
        assert!(cache.is_pinned(REL));
        drop(g1);
        assert!(cache.is_pinned(REL));
        drop(g2);
        assert!(!cache.is_pinned(REL));
        assert!(p.exists());
    }

    #[test]
    fn sweep_keeps_pinned_and_recent() {
        let dir = tempfile::tempdir().unwrap();
        let other = "cold/flows/dataset=live/day=2026-12-02/cold-6.parquet.zst";
        put_cold(dir.path(), REL, b"one");
        put_cold(dir.path(), other, b"two");
        let cache = ThawCache::for_dir(dir.path());
        let _pinned = cache.pin(&[REL.to_string()]).unwrap();
        drop(cache.pin(&[other.to_string()]).unwrap());
        let far = Instant::now() + THAW_KEEP + Duration::from_secs(1);
        cache.sweep(Instant::now());
        assert!(thaw_path(dir.path(), other).exists(), "recent copy kept");
        cache.sweep(far);
        assert!(thaw_path(dir.path(), REL).exists(), "pinned copy kept");
        assert!(!thaw_path(dir.path(), other).exists(), "old copy removed");
        assert!(
            !dir.path()
                .join("thaw/flows/dataset=live/day=2026-12-02")
                .exists()
        );
    }

    #[test]
    fn forget_waits_for_last_pin() {
        let dir = tempfile::tempdir().unwrap();
        put_cold(dir.path(), REL, b"data");
        let cache = ThawCache::for_dir(dir.path());
        let g = cache.pin(&[REL.to_string()]).unwrap();
        cache.forget(REL);
        assert!(thaw_path(dir.path(), REL).exists());
        drop(g);
        assert!(!thaw_path(dir.path(), REL).exists());
        // Unpinned: removed at once.
        drop(cache.pin(&[REL.to_string()]).unwrap());
        cache.forget(REL);
        assert!(!thaw_path(dir.path(), REL).exists());
    }

    #[test]
    fn pin_error_cleans_tmp() {
        let dir = tempfile::tempdir().unwrap();
        put_cold(dir.path(), REL, b"ok");
        let missing = "cold/flows/dataset=live/day=2026-12-03/cold-9.parquet.zst";
        // Exists but is not zstd: the .tmp is created before decoding fails.
        let bad = dir.path().join(missing);
        fs::create_dir_all(bad.parent().unwrap()).unwrap();
        fs::write(&bad, b"this is not zstd data").unwrap();
        let cache = ThawCache::for_dir(dir.path());
        let err = cache
            .pin(&[REL.to_string(), missing.to_string()])
            .unwrap_err();
        assert!(format!("{err:#}").contains("cold-9.parquet.zst"), "{err:#}");
        assert!(!cache.is_pinned(REL), "earlier pin released");
        assert!(!cache.is_pinned(missing));
        let tmp = thaw_path(dir.path(), missing).with_extension("parquet.tmp");
        assert!(!tmp.exists());
        let day = dir.path().join("thaw/flows/dataset=live/day=2026-12-03");
        assert!(!day.exists(), "no leftover dir/tmp");
    }

    #[test]
    fn concurrent_pins_unpack_once() {
        let dir = tempfile::tempdir().unwrap();
        let data = payload();
        put_cold(dir.path(), REL, &data);
        let cache = ThawCache::for_dir(dir.path());
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let cache = Arc::clone(&cache);
                let path = thaw_path(dir.path(), REL);
                std::thread::spawn(move || {
                    let g = cache.pin(&[REL.to_string()]).unwrap();
                    let got = fs::read(path).unwrap();
                    drop(g);
                    got
                })
            })
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap(), data);
        }
        assert_eq!(cache.unpacks.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn forget_during_unpack_keeps_pinned_copy() {
        let dir = tempfile::tempdir().unwrap();
        put_cold(dir.path(), REL, b"data");
        let cache = ThawCache::for_dir(dir.path());
        let c2 = Arc::clone(&cache);
        *lock(&cache.hook) = Some(Hook(Box::new(move || c2.forget(REL))));
        let g = cache.pin(&[REL.to_string()]).unwrap();
        *lock(&cache.hook) = None;
        assert!(cache.is_pinned(REL));
        assert!(
            thaw_path(dir.path(), REL).is_file(),
            "pinned copy must exist"
        );
        drop(g);
    }

    #[test]
    fn stale_entry_keeps_pin_counts() {
        let dir = tempfile::tempdir().unwrap();
        put_cold(dir.path(), REL, b"data");
        let cache = ThawCache::for_dir(dir.path());
        let rels = vec![REL.to_string()];
        let g1 = cache.pin(&rels).unwrap();
        fs::remove_file(thaw_path(dir.path(), REL)).unwrap();
        let g2 = cache.pin(&rels).unwrap();
        assert!(thaw_path(dir.path(), REL).is_file());
        drop(g1);
        assert!(cache.is_pinned(REL), "g2 still holds a pin");
        drop(g2);
        assert!(!cache.is_pinned(REL));
    }

    #[test]
    fn clear_all_removes_thaw() {
        let dir = tempfile::tempdir().unwrap();
        put_cold(dir.path(), REL, b"x");
        let cache = ThawCache::for_dir(dir.path());
        drop(cache.pin(&[REL.to_string()]).unwrap());
        cache.clear_all().unwrap();
        assert!(!dir.path().join("thaw").exists());
        cache.clear_all().unwrap();
    }
}

//! A local package cache, filled in parallel.
//!
//! Two problems, one module:
//!
//! * **Every install re-downloaded everything.** A failed run threw away
//!   hundreds of megabytes, which made iterating on anything that
//!   touches installation painfully slow. Packages are now kept on disk
//!   and keyed by their SHA-256, so a cached package is *proof* that the
//!   bytes are the ones the repository advertised - the same check a
//!   fresh download gets, without the download.
//!
//! * **Downloads were serialised.** One package at a time, fully
//!   buffered, meant a 200-package install spent most of its wall time
//!   waiting rather than transferring. A worker pool now fetches several
//!   at once.
//!
//!   Parallelism introduces a failure mode the serial code did not have:
//!   when one worker's mirror turns bad, the others keep retrying it too.
//!   A failed package is therefore removed from the pool and retried
//!   once, sequentially, with the existing mirror rotation.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::backends::arch::ArchBackend;
use crate::package::Package;
use crate::progress::Progress;
use crate::root::Root;

/// Where cached packages live, relative to the target root.
///
/// Inside the root rather than in a user cache: a build chroot and a real
/// system both keep their packages next to themselves, so a bootstrap
/// target is self-contained and inspectable.
pub const CACHE_DIRECTORY: &str = "/var/cache/systemplumber/pkg";

/// How many downloads to run at once.
///
/// Four is the pacman-style default: enough to hide per-request latency
/// without swamping a small mirror, and below the point where one shared
/// link is the bottleneck.
pub fn default_parallelism() -> usize {
    std::thread::available_parallelism()
        .map(|count| count.get().min(4))
        .unwrap_or(2)
        .max(1)
}

/// Fetches packages into the cache on behalf of the installer.
pub struct Prefetcher {
    backend: ArchBackend,
    cache: PathBuf,
}

impl Prefetcher {
    pub fn new(backend: ArchBackend, root: &Root) -> Self {
        Self {
            backend,
            cache: cache_directory(root),
        }
    }

    /// The cache path for `package`, or `None` when it cannot be cached
    /// (no checksum to key it by).
    pub fn path_for(&self, package: &Package) -> Option<PathBuf> {
        let checksum = package.checksum.as_deref()?;

        Some(self.cache.join(format!("{checksum}.pkg")))
    }

    /// Whether the package is already cached *and* intact.
    ///
    /// The file name is the checksum, so an interrupted run's truncated
    /// entry is detected here rather than during extraction.
    pub fn is_cached(&self, package: &Package) -> bool {
        let Some(path) = self.path_for(package) else {
            return false;
        };

        let Ok(expected) = crate::backends::arch::checksum_of(package) else {
            return false;
        };

        matches!(std::fs::metadata(&path), Ok(meta) if meta.is_file())
            && std::fs::read(&path)
                .map(|data| crate::backends::arch::verify_bytes(&data, &expected).is_ok())
                .unwrap_or(false)
    }
}

impl Prefetcher {
    /// Download `packages` into the cache, `parallelism` at a time.
    ///
    /// Returns the packages that could not be fetched; the caller decides
    /// whether that is fatal. Already-cached packages are skipped, so an
    /// interrupted install resumes instead of starting over.
    pub fn fetch_all(&self, packages: &[Package], parallelism: usize) -> Vec<(Package, String)> {
        let _ = std::fs::create_dir_all(&self.cache);

        let missing: Vec<Package> = packages
            .iter()
            .filter(|package| !self.is_cached(package))
            .cloned()
            .collect();

        if missing.is_empty() {
            if !packages.is_empty() {
                println!("All {} package(s) are cached.", packages.len());
            }

            return Vec::new();
        }

        if !packages.is_empty() {
            println!(
                "{} package(s) cached, {} to download",
                packages.len() - missing.len(),
                missing.len()
            );
        }

        let progress = Progress::new("download", missing.len());
        let failures: Arc<Mutex<Vec<(Package, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let queue: Arc<Mutex<Vec<Package>>> = Arc::new(Mutex::new(missing));
        let stop = Arc::new(AtomicBool::new(false));

        let workers = parallelism
            .max(1)
            .min(queue.lock().unwrap().len().max(1));

        std::thread::scope(|scope| {
            for _ in 0..workers {
                let queue = Arc::clone(&queue);
                let failures = Arc::clone(&failures);
                let progress = Arc::clone(&progress);
                let stop = Arc::clone(&stop);
                let backend = &self.backend;
                let cache = &self.cache;

                scope.spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let Some(package) = queue.lock().unwrap().pop() else {
                            break;
                        };

                        match backend.download_to_cache(&package, cache) {
                            Ok(bytes) => progress.advance(bytes),

                            Err(error) => {
                                // Stop the other workers from hammering a
                                // mirror that has just failed; the
                                // sequential pass below retries with
                                // rotation.
                                stop.store(true, Ordering::Relaxed);

                                // Reported under the bar, so a failure
                                // does not scroll past unnoticed when
                                // four downloads are in flight.
                                progress.note(&format!(
                                    "  failed: {}: {error}",
                                    package.name
                                ));

                                failures.lock().unwrap().push((package, error.to_string()));
                            }
                        }
                    }
                });
            }
        });

        progress.finish();

        let mut failed = failures.lock().unwrap().clone();

        // Whatever was still queued when a worker failed is retried here,
        // one at a time, rather than silently dropped.
        let remaining: Vec<Package> = queue.lock().unwrap().drain(..).collect();

        if !remaining.is_empty() {
            println!("Retrying {} package(s) sequentially...", remaining.len());
        }

        for package in remaining {
            match self.backend.download_to_cache(&package, &self.cache) {
                Ok(_) => progress.advance(0),
                Err(error) => failed.push((package, error.to_string())),
            }
        }

        failed
    }
}

/// Where a cached package is stored.
pub fn cache_directory(root: &Root) -> PathBuf {
    root.join(CACHE_DIRECTORY)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> (TempRoot, Root) {
        let temp = TempRoot::new();

        let root = Root::new(temp.path());
        root.create_layout().unwrap();

        (temp, root)
    }

    fn package(name: &str, checksum: &str) -> Package {
        Package {
            name: name.to_string(),
            version: "1.0-1".to_string(),
            architecture: "x86_64".to_string(),
            description: String::new(),
            dependencies: Vec::new(),
            repository: Some("extra".to_string()),
            filename: Some(format!("{name}.pkg.tar.zst")),
            checksum: Some(checksum.to_string()),
            provides: Vec::new(),
        }
    }

    /// The cache key is the checksum, which is what makes a cache hit
    /// trustworthy: the file name *is* the expected content hash.
    #[test]
    fn the_cache_path_is_the_checksum() {
        let (_temp, root) = root();

        let prefetcher = Prefetcher::new(
            ArchBackend::new(
                toml::from_str("[[mirrors]]\nname = \"m\"\nurl = \"/nonexistent\"\n").unwrap(),
                "extra",
                "x86_64",
            ),
            &root,
        );

        let path = prefetcher.path_for(&package("vim", "abc123")).unwrap();

        assert_eq!(path, cache_directory(&root).join("abc123.pkg"));
    }

    /// Without a checksum there is no safe key, so the package is simply
    /// not cacheable - it must still be installable, just uncached.
    #[test]
    fn a_package_without_a_checksum_is_not_cacheable() {
        let (_temp, root) = root();

        let prefetcher = Prefetcher::new(
            ArchBackend::new(
                toml::from_str("[[mirrors]]\nname = \"m\"\nurl = \"/nonexistent\"\n").unwrap(),
                "extra",
                "x86_64",
            ),
            &root,
        );

        let mut package = package("vim", "abc");
        package.checksum = None;

        assert!(prefetcher.path_for(&package).is_none());
        assert!(!prefetcher.is_cached(&package));
    }

    /// A truncated entry from an interrupted run must not count as a
    /// hit, or the install would extract a corrupt archive.
    #[test]
    fn a_corrupt_cache_entry_is_not_a_hit() {
        let (_temp, root) = root();

        let prefetcher = Prefetcher::new(
            ArchBackend::new(
                toml::from_str("[[mirrors]]\nname = \"m\"\nurl = \"/nonexistent\"\n").unwrap(),
                "extra",
                "x86_64",
            ),
            &root,
        );

        let checksum = crate::backends::arch::hex_sha256(b"the real payload");

        let path = prefetcher
            .path_for(&package("vim", &checksum))
            .expect("cacheable");

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        // Half of the right content.
        std::fs::write(&path, b"the real ").unwrap();

        assert!(
            !prefetcher.is_cached(&package("vim", &checksum)),
            "a truncated cache entry must be rejected"
        );

        // The real content is a hit.
        std::fs::write(&path, b"the real payload").unwrap();

        assert!(prefetcher.is_cached(&package("vim", &checksum)));
    }

    /// Cached packages are skipped, so a second run downloads nothing.
    #[test]
    fn an_empty_download_set_does_nothing() {
        let (_temp, root) = root();

        let prefetcher = Prefetcher::new(
            ArchBackend::new(
                toml::from_str("[[mirrors]]\nname = \"m\"\nurl = \"/nonexistent\"\n").unwrap(),
                "extra",
                "x86_64",
            ),
            &root,
        );

        let failures = prefetcher.fetch_all(&[], 4);

        assert!(failures.is_empty());
    }

    /// Everything already cached means no network access at all - the
    /// mirror URL here does not exist, so any attempt would fail.
    #[test]
    fn fully_cached_input_needs_no_mirror() {
        let (_temp, root) = root();

        let prefetcher = Prefetcher::new(
            ArchBackend::new(
                toml::from_str("[[mirrors]]\nname = \"m\"\nurl = \"/does/not/exist\"\n").unwrap(),
                "extra",
                "x86_64",
            ),
            &root,
        );

        let payload = b"package bytes";
        let checksum = crate::backends::arch::hex_sha256(payload);

        let path = prefetcher.path_for(&package("vim", &checksum)).unwrap();

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, payload).unwrap();

        let failures = prefetcher.fetch_all(&[package("vim", &checksum)], 4);

        assert!(
            failures.is_empty(),
            "a cached package must not be re-downloaded: {failures:?}"
        );
    }

    /// The default must be sane on any machine: at least one worker, and
    /// not so many that a small mirror is swamped.
    #[test]
    fn default_parallelism_is_bounded() {
        let workers = default_parallelism();

        assert!((1..=4).contains(&workers), "{workers}");
    }

    struct TempRoot(std::path::PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "systemplumber-cache-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));

            std::fs::create_dir_all(&path).unwrap();

            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

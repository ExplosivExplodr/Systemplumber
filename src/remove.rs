//! Removing installed packages.
//!
//! Removal is driven entirely by the installation records: only paths
//! listed in a package's own record are touched, and a path that another
//! installed package also owns is left alone. That is why installs now
//! record their file list — without it, `remove` would have to guess.

use std::collections::HashSet;

use sha2::{Digest, Sha256};

use crate::installed::{InstalledDatabase, InstalledPackage};
use crate::root::Root;

pub struct Remover {
    root: Root,
    installed: InstalledDatabase,
    deleted: usize,
    kept: usize,
    pruned: usize,
    missing: usize,
    /// Files edited since installation that were left in place.
    modified: Vec<String>,
    /// Delete files even when their contents changed after install.
    force: bool,
}

impl Remover {
    pub fn new(root: Root) -> anyhow::Result<Self> {
        let installed = InstalledDatabase::load(&root)?;

        Ok(Self {
            root,
            installed,
            deleted: 0,
            kept: 0,
            pruned: 0,
            missing: 0,
            modified: Vec::new(),
            force: false,
        })
    }

    /// Delete files even when they were modified after installation.
    pub fn force(mut self, force: bool) -> Self {
        self.force = force;

        self
    }

    /// Remove `names`.
    ///
    /// `ignore_dependents` skips the "still required by" refusal, which
    /// is otherwise the safe default.
    pub fn remove(&mut self, names: &[String], ignore_dependents: bool) -> anyhow::Result<()> {
        for name in names {
            if !self.installed.is_installed(name) {
                anyhow::bail!("package {name} is not installed");
            }
        }

        if !ignore_dependents {
            self.refuse_if_required(names)?;
        }

        // Every file owned by a package that is *not* being removed must
        // survive, even if a removed package also lists it.
        let survivors: HashSet<String> = self
            .installed
            .packages
            .values()
            .filter(|package| !names.contains(&package.name))
            .flat_map(|package| package.files.iter().cloned())
            .collect();

        for name in names {
            let package = self
                .installed
                .get(name)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("package {name} is not installed"))?;

            self.remove_package(&package, &survivors)?;
        }

        println!(
            "Removed {} file(s), kept {} shared, pruned {} empty directories{}.",
            self.deleted,
            self.kept,
            self.pruned,
            if self.missing > 0 {
                format!(", {} already missing", self.missing)
            } else {
                String::new()
            }
        );

        if !self.modified.is_empty() {
            println!();
            println!(
                "Kept {} file(s) that were modified after installation:",
                self.modified.len()
            );

            for path in &self.modified {
                println!("  {path}");
            }

            println!();
            println!("The package record was removed. Delete the files above with");
            println!("`flush remove --force`, or keep them deliberately.");
        }

        Ok(())
    }

    fn refuse_if_required(&self, names: &[String]) -> anyhow::Result<()> {
        let mut blockers = Vec::new();

        for name in names {
            for dependent in self.installed.required_by(name) {
                // Something that is itself being removed does not block.
                if names.contains(&dependent.name) {
                    continue;
                }

                blockers.push(format!("{} is required by {}", name, dependent.name));
            }
        }

        if blockers.is_empty() {
            return Ok(());
        }

        anyhow::bail!(
            "refusing to remove; pass --ignore-dependents to override:\n  {}",
            blockers.join("\n  ")
        )
    }

    /// Undo a single package install, for rollback after a failed
    /// transaction.
    ///
    /// Unlike [`Remover::remove`] this skips the dependent check (the
    /// caller is unwinding a transaction it just started) and does not
    /// print per-package progress.
    pub fn rollback(&mut self, name: &str) -> anyhow::Result<()> {
        let package = self.installed.get(name).cloned();

        let Some(package) = package else {
            return Ok(());
        };

        // Files still owned by other packages must survive: a dependency
        // installed earlier may also ship a shared path.
        let survivors: HashSet<String> = self
            .installed
            .packages
            .values()
            .filter(|other| other.name != name)
            .flat_map(|other| other.files.iter().cloned())
            .collect();

        let mut directories: Vec<&String> = package
            .files
            .iter()
            .filter(|path| !survivors.contains(*path))
            .filter(|path| self.is_directory(path))
            .collect();

        directories.sort_by_key(|path| std::cmp::Reverse(path.matches('/').count()));

        for path in &package.files {
            if survivors.contains(path) || self.is_directory(path) {
                continue;
            }

            self.delete_file(path);
        }

        for path in directories {
            self.prune_directory(path);
        }

        self.installed.forget(&self.root, name)?;

        Ok(())
    }

    fn remove_package(
        &mut self,
        package: &InstalledPackage,
        survivors: &HashSet<String>,
    ) -> anyhow::Result<()> {
        println!("Removing {} {}", package.name, package.version);

        // Files first, then directories deepest-first so parents become
        // empty before we try to prune them.
        let mut directories: Vec<&String> = package
            .files
            .iter()
            .filter(|path| !survivors.contains(*path))
            .filter(|path| self.is_directory(path))
            .collect();

        directories.sort_by_key(|path| std::cmp::Reverse(path.matches('/').count()));

        for path in &package.files {
            if survivors.contains(path) {
                self.kept += 1;
                continue;
            }

            if self.is_directory(path) {
                continue;
            }

            // Never silently destroy a file the user edited after install.
            if !self.force && self.is_modified(path, package.checksums.get(path)) == Some(true) {
                self.modified.push(path.clone());
                continue;
            }

            self.delete_file(path);
        }

        for path in directories {
            self.prune_directory(path);
        }

        self.installed.forget(&self.root, &package.name)?;

        Ok(())
    }

    fn target(&self, path: &str) -> std::path::PathBuf {
        self.root.join(path)
    }

    fn is_directory(&self, path: &str) -> bool {
        self.target(path).is_dir()
    }

    fn delete_file(&mut self, path: &str) {
        let target = self.target(path);

        match std::fs::remove_file(&target) {
            Ok(()) => self.deleted += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => self.missing += 1,
            Err(error) => eprintln!("warning: could not remove {}: {error}", target.display()),
        }
    }

    /// Whether `path` still matches the digest recorded at install time.
    ///
    /// `None` when the record predates checksums, in which case the caller
    /// keeps the old, unconditional behaviour.
    fn is_modified(&self, path: &str, expected: Option<&String>) -> Option<bool> {
        let expected = expected?;

        let bytes = std::fs::read(self.target(path)).ok()?;

        let mut hasher = Sha256::new();
        hasher.update(&bytes);

        let actual: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();

        Some(!actual.eq_ignore_ascii_case(expected))
    }

    /// Remove `path` if it is now empty. Never recurses: only directories
    /// the package owned are considered, and only when empty.
    fn prune_directory(&mut self, path: &str) {
        if !is_safe_to_prune(path) {
            return;
        }

        let target = self.target(path);

        match std::fs::remove_dir(&target) {
            Ok(()) => self.pruned += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            // Not empty: something else lives there.
            Err(_) => {}
        }
    }
}

/// Guard against ever pruning a system-level directory, even if a
/// record lists it.
///
/// Judged on the *recorded*, root-relative path: `--root /tmp/x` must
/// not make `/usr` look three levels deep just because the test root is.
fn is_safe_to_prune(recorded: &str) -> bool {
    let depth = recorded.split('/').filter(|part| !part.is_empty()).count();

    // `/usr`, `/etc`, `/var`, `/boot` and friends always have at least
    // one more level below the filesystem root.
    depth > 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_prunes_system_level_directories() {
        for path in ["/usr", "/etc", "/var", "/boot"] {
            assert!(!is_safe_to_prune(path), "{path} must never be pruned");
        }
    }

    /// Regression: judging depth by the on-disk path made `/usr` look
    /// three levels deep under `--root /tmp/x`, so `remove` deleted it.
    #[test]
    fn test_root_prefix_does_not_make_system_dirs_prunable() {
        assert!(!is_safe_to_prune("/usr"));
        assert!(!is_safe_to_prune("/boot"));
        assert!(!is_safe_to_prune("/var"));
    }

    #[test]
    fn prunes_directories_below_the_system_level() {
        for path in [
            "/usr/share/flush-test",
            "/usr/bin",
            "/etc/systemplumber",
            "/usr/share",
        ] {
            assert!(is_safe_to_prune(path), "{path} should be prunable");
        }
    }

    /// End-to-end removal behaviour against a real temporary root.
    mod removal {
        use super::*;
        use crate::installed::InstalledPackage;
        use crate::package::Package;
        use std::collections::BTreeMap;

        fn root_with(files: &[(&str, &str)]) -> (Root, Vec<(String, String)>) {
            let dir = std::env::temp_dir().join(format!(
                "flush-remove-test-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));

            let _ = std::fs::remove_dir_all(&dir);

            let root = Root::new(dir);

            let mut written = Vec::new();

            for (path, contents) in files {
                let target = root.join(path);
                std::fs::create_dir_all(target.parent().unwrap()).unwrap();
                std::fs::write(&target, contents).unwrap();

                let mut hasher = Sha256::new();
                hasher.update(contents.as_bytes());
                let digest: String = hasher
                    .finalize()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();

                written.push((path.to_string(), digest));
            }

            (root, written)
        }

        fn record(name: &str, files: &[(String, String)]) -> InstalledPackage {
            let package = Package {
                name: name.to_string(),
                version: "1.0-1".to_string(),
                architecture: "x86_64".to_string(),
                description: String::new(),
                dependencies: Vec::new(),
                repository: Some("extra".to_string()),
                filename: None,
                checksum: None,
                provides: Vec::new(),
            };

            InstalledPackage::with_checksums(
                &package,
                files.iter().map(|(path, _)| path.clone()).collect(),
                files.iter().cloned().collect::<BTreeMap<String, String>>(),
            )
        }

        /// Regression: `remove` used to delete whatever sat at a recorded
        /// path, silently destroying a file the user had edited.
        #[test]
        fn a_modified_file_is_kept_and_reported() {
            let (root, files) = root_with(&[("/usr/bin/tool", "original")]);

            std::fs::write(root.join("/usr/bin/tool"), "edited by the user").unwrap();

            let mut database = InstalledDatabase::load(&root).unwrap();
            database.save(&root, record("tool", &files)).unwrap();

            let mut remover = Remover::new(root.clone()).unwrap();
            remover.remove(&["tool".to_string()], true).unwrap();

            assert!(
                root.join("/usr/bin/tool").exists(),
                "the edited file must survive"
            );
            assert_eq!(remover.modified, ["/usr/bin/tool"]);

            let _ = std::fs::remove_dir_all(root.path());
        }

        #[test]
        fn an_unmodified_file_is_removed() {
            let (root, files) = root_with(&[("/usr/bin/tool", "original")]);

            let mut database = InstalledDatabase::load(&root).unwrap();
            database.save(&root, record("tool", &files)).unwrap();

            let mut remover = Remover::new(root.clone()).unwrap();
            remover.remove(&["tool".to_string()], true).unwrap();

            assert!(!root.join("/usr/bin/tool").exists());
            assert!(remover.modified.is_empty());

            let _ = std::fs::remove_dir_all(root.path());
        }

        #[test]
        fn force_deletes_modified_files() {
            let (root, files) = root_with(&[("/usr/bin/tool", "original")]);

            std::fs::write(root.join("/usr/bin/tool"), "edited").unwrap();

            let mut database = InstalledDatabase::load(&root).unwrap();
            database.save(&root, record("tool", &files)).unwrap();

            let mut remover = Remover::new(root.clone()).unwrap().force(true);
            remover.remove(&["tool".to_string()], true).unwrap();

            assert!(!root.join("/usr/bin/tool").exists());

            let _ = std::fs::remove_dir_all(root.path());
        }
    }
}

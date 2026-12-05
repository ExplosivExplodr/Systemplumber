//! Records of what is actually installed in a root.
//!
//! `sync` stores what the *repositories offer*; this stores what the
//! target filesystem *contains*. Without it `remove` cannot know which
//! files to delete and `update` cannot tell what is already installed,
//! which is why installs previously left no trace at all.
//!
//! Layout: one TOML file per package under
//! `/var/lib/systemplumber/local/<name>/info.toml`. Keeping a file per
//! package means a corrupted record only loses one entry, and the files
//! are readable without this program.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::root::Root;

/// One installed package and everything it put on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledPackage {
    pub name: String,
    pub version: String,
    pub architecture: String,

    #[serde(default)]
    pub repository: Option<String>,

    /// The dependency expressions the package declared, so `remove` can
    /// warn when something installed still needs it.
    #[serde(default)]
    pub dependencies: Vec<String>,

    /// Every filesystem entry the package created, as absolute paths
    /// relative to the target root (for example `/usr/bin/busybox`).
    /// Directories are listed too, so `remove` can prune them when they
    /// become empty.
    #[serde(default)]
    pub files: Vec<String>,

    /// SHA-256 of each regular file as installed, keyed by path.
    ///
    /// Lets `remove` notice that a file was edited after installation
    /// instead of deleting the user's changes without a word. Empty for
    /// records written before this field existed, in which case removal
    /// falls back to deleting unconditionally.
    #[serde(default)]
    pub checksums: std::collections::BTreeMap<String, String>,
}

impl InstalledPackage {
    pub fn new(package: &crate::package::Package, files: Vec<String>) -> Self {
        Self {
            name: package.name.clone(),
            version: package.version.clone(),
            architecture: package.architecture.clone(),
            repository: package.repository.clone(),
            dependencies: package.dependencies.clone(),
            files,
            checksums: std::collections::BTreeMap::new(),
        }
    }

    /// Same as [`InstalledPackage::new`], recording each file's digest.
    pub fn with_checksums(
        package: &crate::package::Package,
        files: Vec<String>,
        checksums: std::collections::BTreeMap<String, String>,
    ) -> Self {
        Self {
            checksums,
            ..Self::new(package, files)
        }
    }
}

/// Every installed package in a root, keyed by name.
#[derive(Debug, Default)]
pub struct InstalledDatabase {
    pub packages: BTreeMap<String, InstalledPackage>,
}

impl InstalledDatabase {
    /// Where the per-package records live.
    pub fn directory(root: &Root) -> PathBuf {
        root.package_db().join("local")
    }

    pub fn load(root: &Root) -> anyhow::Result<Self> {
        let directory = Self::directory(root);

        let mut packages = BTreeMap::new();

        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            // Nothing installed yet.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self { packages });
            }
            Err(error) => return Err(error.into()),
        };

        for entry in entries {
            let path = entry?.path();

            if !path.is_dir() {
                continue;
            }

            let info = path.join("info.toml");

            if !info.exists() {
                continue;
            }

            let package = Self::read_info(&info)?;

            packages.insert(package.name.clone(), package);
        }

        Ok(Self { packages })
    }

    fn read_info(path: &Path) -> anyhow::Result<InstalledPackage> {
        let contents = std::fs::read_to_string(path)?;

        toml::from_str(&contents)
            .map_err(|error| anyhow::anyhow!("invalid record {}: {error}", path.display()))
    }

    pub fn get(&self, name: &str) -> Option<&InstalledPackage> {
        self.packages.get(name)
    }

    pub fn is_installed(&self, name: &str) -> bool {
        self.packages.contains_key(name)
    }

    /// Record `package` as installed, replacing any previous record.
    pub fn save(&mut self, root: &Root, package: InstalledPackage) -> anyhow::Result<()> {
        let directory = Self::directory(root).join(&package.name);

        std::fs::create_dir_all(&directory)?;

        let contents = toml::to_string_pretty(&package)?;

        std::fs::write(directory.join("info.toml"), contents)?;

        self.packages.insert(package.name.clone(), package);

        Ok(())
    }

    /// Forget `package`, leaving its files untouched.
    pub fn forget(&mut self, root: &Root, name: &str) -> anyhow::Result<()> {
        let directory = Self::directory(root).join(name);

        match std::fs::remove_dir_all(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        self.packages.remove(name);

        Ok(())
    }

    /// Installed packages whose dependency list mentions `name`.
    ///
    /// This is a name-level check on purpose: a richer capability-aware
    /// check belongs with the resolver, and being conservative here
    /// only means an extra warning, never a wrongly deleted file.
    pub fn required_by(&self, name: &str) -> Vec<&InstalledPackage> {
        self.packages
            .values()
            .filter(|package| package.name != name)
            .filter(|package| {
                package.dependencies.iter().any(|dependency| {
                    // `foo`, `foo>=1.0`, `foo.so=1-64` all mention `foo`.
                    let dependency_name = dependency
                        .split(['<', '>', '='])
                        .next()
                        .unwrap_or(dependency)
                        .trim();

                    dependency_name == name
                })
            })
            .collect()
    }
}

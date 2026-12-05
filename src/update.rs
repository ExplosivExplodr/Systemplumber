//! Upgrading installed packages.
//!
//! An update is "sync the catalog, then install anything with a newer
//! version". Version comparison uses the ported `vercmp` rather than
//! string ordering, so `1.10` correctly beats `1.9`.

use crate::bootstrap_init::BootstrapSystem;
use crate::catalog::PackageCatalog;
use crate::install::Installer;
use crate::installed::InstalledDatabase;
use crate::mirrorlist::MirrorList;
use crate::root::Root;
use crate::version;

pub struct Updater {
    root: Root,
    catalog: PackageCatalog,
    mirrorlist: MirrorList,
}

/// One package with a newer version available.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upgrade {
    pub name: String,
    pub installed: String,
    pub available: String,
}

impl Updater {
    pub fn new(root: Root, catalog: PackageCatalog, mirrorlist: MirrorList) -> Self {
        Self {
            root,
            catalog,
            mirrorlist,
        }
    }

    /// Packages where the catalog offers something newer than what is
    /// installed, sorted by name.
    pub fn plan(&mut self) -> anyhow::Result<Vec<Upgrade>> {
        let installed = InstalledDatabase::load(&self.root)?;

        let mut upgrades = Vec::new();

        for package in installed.packages.values() {
            let candidate = match self.catalog.find(&package.name)? {
                Some(candidate) => candidate,
                // Installed from a repository that is no longer synced.
                None => continue,
            };

            if version::cmp(&candidate.version, &package.version).is_gt() {
                upgrades.push(Upgrade {
                    name: package.name.clone(),
                    installed: package.version.clone(),
                    available: candidate.version.clone(),
                });
            }
        }

        upgrades.sort_by(|a, b| a.name.cmp(&b.name));

        Ok(upgrades)
    }

    /// Upgrade everything, or only `only` when given.
    pub fn run(&mut self, only: Option<&[String]>, dry_run: bool) -> anyhow::Result<()> {
        let upgrades = self.plan()?;

        let selected: Vec<Upgrade> = match only {
            Some(names) => upgrades
                .into_iter()
                .filter(|upgrade| names.contains(&upgrade.name))
                .collect(),
            None => upgrades,
        };

        if selected.is_empty() {
            println!("Everything is up to date.");
            return Ok(());
        }

        println!("{} upgrade(s) available:", selected.len());

        for upgrade in &selected {
            println!(
                "  {} {} -> {} (vercmp {:+})",
                upgrade.name,
                upgrade.installed,
                upgrade.available,
                version::vercmp(&upgrade.available, &upgrade.installed)
            );
        }

        if dry_run {
            println!("Dry run: nothing installed.");
            return Ok(());
        }

        let system = BootstrapSystem::new(self.root.clone());

        let catalog = PackageCatalog::open(&self.root.package_db().join("packages.db"))?;

        let mut installer = Installer::new(system, catalog, self.mirrorlist.clone());

        for upgrade in &selected {
            // Reinstalling by name picks up the catalog's newer version
            // along with any dependencies the new version added.
            if let Err(error) = installer.install(&upgrade.name) {
                anyhow::bail!("failed to upgrade {}: {}", upgrade.name, error);
            }
        }

        println!("Upgraded {} package(s).", selected.len());

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::version::cmp;

    /// The reason `update` needs a real version comparison at all.
    #[test]
    fn newer_versions_are_detected_numerically() {
        assert!(cmp("1.10", "1.9").is_gt(), "1.10 is newer than 1.9");
        assert!(cmp("1.0rc1", "1.0").is_lt(), "a release candidate is older");
        assert!(cmp("2.0", "2.0-13").is_eq());
        assert!(cmp("1:1.0", "2.0").is_gt(), "the epoch wins");
    }

    /// `vercmp` is the `-1/0/1` form of the same comparison, exposed for
    /// user-facing output and diagnostics.
    #[test]
    fn vercmp_agrees_with_cmp() {
        use crate::version::{cmp, vercmp};

        for (a, b) in [
            ("1.9", "1.10"),
            ("1.10", "1.9"),
            ("1.0-1", "1.0"),
            ("2:1.0", "1:9.9"),
        ] {
            let ordering = cmp(a, b);
            let expected = match ordering {
                std::cmp::Ordering::Less => -1,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            };

            assert_eq!(vercmp(a, b), expected, "{a} vs {b}");
        }
    }
}

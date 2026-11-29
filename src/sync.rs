use crate::database::PackageDatabase;
use crate::mirrorlist::MirrorList;
use crate::package::Package;
use crate::repositories::arch::ArchRepository;
use crate::root::Root;

pub struct Sync {
    root: Root,
}

impl Sync {
    pub fn new(root: Root) -> Self {
        Self { root }
    }

    /// Which config file is in effect, for messages.
    fn config_path(&self) -> std::path::PathBuf {
        let primary = self.root.config();

        if primary.exists() {
            primary
        } else {
            self.root.mirrorlist()
        }
    }

    /// The architecture to sync for.
    ///
    /// Precedence: `bootstrap.toml`'s `[system] architecture` (an explicit
    /// build target), then `systemplumber.toml`'s top-level `architecture`,
    /// then the host default.
    fn target_architecture(&self, mirrorlist: &MirrorList) -> String {
        if let Ok(config) = crate::bootstrap::BootstrapConfig::load(&self.root.bootstrap_config()) {
            return config.system.architecture;
        }

        match mirrorlist.architecture() {
            Some(architecture) => architecture.to_string(),
            None => "x86_64".to_string(),
        }
    }

    pub fn run(&self) -> anyhow::Result<()> {
        let mirrorlist = MirrorList::load_for(&self.root)?;

        let architecture = self.target_architecture(&mirrorlist);

        println!("Configuration: {}", self.config_path().display());
        println!("Mirror preference: {:?}", mirrorlist.prefer);
        println!("Repository layout: {}", mirrorlist.layout);
        println!("Target architecture: {architecture}");

        println!("Mirrors available: {}", mirrorlist.mirrors.len());

        // Which repositories exist depends on the layout *and* the
        // architecture: `multilib` is x86_64-only, and ALARM adds its own
        // `alarm` repository.
        let mut repository_names: Vec<String> = mirrorlist
            .layout
            .repositories(&architecture)
            .into_iter()
            .map(str::to_string)
            .collect();

        // A generic layout cannot enumerate its repositories, so the
        // mirrorlist has to; a mixed mirrorlist that describes several
        // trees (Arch plus Debian, say) is only synced for the
        // repositories some mirror actually carries.
        repository_names.extend(mirrorlist.declared_repositories());

        repository_names.sort();
        repository_names.dedup();

        let repositories: Vec<ArchRepository> = repository_names
            .into_iter()
            .filter(|name| mirrorlist.carries_any(name, &architecture))
            .map(|name| ArchRepository::new(name, architecture.clone()))
            .collect();

        if repositories.is_empty() {
            anyhow::bail!(
                "no repository is served by any mirror for {architecture}; \
                 declare `repositories = [...]` on a mirror in {}",
                self.config_path().display()
            );
        }

        let mut all_packages = Vec::new();
        let mut synced_repositories: Vec<String> = Vec::new();

        for repository in &repositories {
            println!("\nSyncing repository: {}", repository.name());

            // A mirror is allowed to carry only some repositories (many
            // carry core+extra but no multilib). Warn like pacman does
            // and keep the rest of the sync going.
            let mut packages = match repository.sync(&mirrorlist) {
                Ok(packages) => packages,
                Err(error) => {
                    eprintln!(
                        "warning: skipping repository {}: {error}",
                        repository.name()
                    );
                    continue;
                }
            };

            synced_repositories.push(repository.name().to_string());

            for package in &mut packages {
                package.repository = Some(repository.name().to_string());
            }

            all_packages.extend(packages);
        }

        if synced_repositories.is_empty() {
            anyhow::bail!("no repository could be synchronized from any mirror");
        }

        println!("\nPackages synchronized: {}", all_packages.len());

        let database_path = self.root.package_db().join("packages.db");

        let mut database = PackageDatabase::load(&database_path)?;

        // Merge rather than replace: a mirror (or a `--root` reused with
        // a different mirrorlist) may serve only some repositories, and
        // wiping the catalog would silently drop every package that was
        // not re-synced this round. Only repositories that were actually
        // synchronized are replaced.
        let kept = merge_repository_packages(&mut database, all_packages, &synced_repositories);

        database.save(&database_path)?;

        println!(
            "Package metadata synchronized: {} packages in the catalog ({} carried over).",
            database.packages.len(),
            kept
        );

        println!("Database: {}", database_path.display());

        Ok(())
    }
}

/// Replace every package belonging to `synced_repositories` with the
/// freshly synchronized ones, and leave everything else untouched.
///
/// Returns how many packages were carried over from repositories that
/// were not part of this sync round.
fn merge_repository_packages(
    database: &mut PackageDatabase,
    mut fresh: Vec<Package>,
    synced_repositories: &[String],
) -> usize {
    let replaced = |package: &Package| {
        package
            .repository
            .as_ref()
            .is_some_and(|name| synced_repositories.iter().any(|synced| synced == name))
    };

    database.packages.retain(|package| !replaced(package));

    // What is still here belongs to repositories that were not synced
    // this round. Count distinct names (a name may legitimately exist in
    // several repositories) rather than rows.
    let mut carried: Vec<&str> = database
        .packages
        .iter()
        .map(|package| package.name.as_str())
        .collect();
    carried.sort_unstable();
    carried.dedup();
    let carried_over = carried.len();

    fresh.sort_by(|a, b| a.name.cmp(&b.name));

    for package in fresh {
        // Upsert, not add: the incoming package may share its name with
        // one from a repository that is not part of this sync round.
        database.upsert(package);
    }

    carried_over
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(name: &str, repository: &str) -> Package {
        Package {
            name: name.to_string(),
            version: "1.0-1".to_string(),
            architecture: "x86_64".to_string(),
            description: String::new(),
            dependencies: Vec::new(),
            repository: Some(repository.to_string()),
            filename: Some(format!("{name}.pkg.tar.zst")),
            checksum: None,
            provides: Vec::new(),
        }
    }

    fn names(database: &PackageDatabase) -> Vec<&str> {
        let mut names: Vec<&str> = database.packages.iter().map(|p| p.name.as_str()).collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn repositories_not_synced_this_run_survive() {
        let mut database = PackageDatabase::new();
        database.upsert(package("extra-a", "extra"));
        database.upsert(package("multilib-a", "multilib"));
        database.upsert(package("multilib-b", "multilib"));

        // A mirror that only serves `extra`: `multilib` is not synced,
        // so its two packages must be carried over untouched.
        let fresh = vec![package("extra-a", "extra"), package("extra-b", "extra")];
        let kept = merge_repository_packages(&mut database, fresh, &["extra".to_string()]);

        assert_eq!(kept, 2, "both multilib packages must be carried over");
        assert_eq!(
            names(&database),
            ["extra-a", "extra-b", "multilib-a", "multilib-b"]
        );
    }

    #[test]
    fn same_name_from_two_repositories_coexist() {
        let mut database = PackageDatabase::new();
        database.upsert(package("shared", "extra"));

        merge_repository_packages(
            &mut database,
            vec![package("shared", "core")],
            &["core".to_string()],
        );

        let repositories: Vec<&str> = database
            .packages
            .iter()
            .filter(|package| package.name == "shared")
            .filter_map(|package| package.repository.as_deref())
            .collect();

        assert_eq!(repositories, ["extra", "core"]);
    }

    #[test]
    fn resyncing_replaces_stale_packages_of_that_repository() {
        let mut database = PackageDatabase::new();
        database.upsert(package("removed-upstream", "core"));

        let fresh = vec![package("core-a", "core")];
        merge_repository_packages(&mut database, fresh, &["core".to_string()]);

        assert_eq!(names(&database), ["core-a"]);
    }
}

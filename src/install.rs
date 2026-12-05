use crate::backends::arch::ArchBackend;
use crate::bootstrap_init::BootstrapSystem;
use crate::catalog::PackageCatalog;
use crate::dependency::DependencyResolver;
use crate::installed::{InstalledDatabase, InstalledPackage};
use crate::mirrorlist::MirrorList;
use crate::package::Package;

pub struct Installer {
    system: BootstrapSystem,
    catalog: PackageCatalog,
    mirrorlist: MirrorList,
    installed: InstalledDatabase,
    /// Target architecture: selects packages and drives the resolver's
    /// provider ranking.
    architecture: String,
}

impl Installer {
    pub fn new(system: BootstrapSystem, catalog: PackageCatalog, mirrorlist: MirrorList) -> Self {
        Self {
            system,
            catalog,
            mirrorlist,
            installed: InstalledDatabase::default(),
            architecture: "x86_64".to_string(),
        }
    }

    /// Install for a specific target architecture.
    pub fn with_architecture(mut self, architecture: impl Into<String>) -> Self {
        self.architecture = architecture.into();

        self
    }

    pub fn prepare(&mut self) -> anyhow::Result<()> {
        self.system.initialize()?;

        self.installed = InstalledDatabase::load(&self.system.root)?;

        Ok(())
    }

    pub fn install(&mut self, name: &str) -> anyhow::Result<()> {
        self.install_names(&[name.to_string()])
    }

    /// Install several packages as one resolution and one download batch.
    ///
    /// `bootstrap` used to call [`Installer::install`] once per package,
    /// which re-resolved the dependency graph each time and downloaded
    /// strictly one package at a time. Resolving and fetching the whole
    /// set together is both faster and more correct: a shared dependency
    /// is resolved and fetched once.
    pub fn install_names(&mut self, names: &[String]) -> anyhow::Result<()> {
        self.prepare()?;

        let mut resolver =
            DependencyResolver::new(&mut self.catalog).with_architecture(self.architecture.clone());

        let plan = resolver.resolve(names)?;

        println!("Resolved {} package(s):", plan.packages.len());

        for package in &plan.packages {
            println!("  {} {}", package.name, package.version);
        }

        // Journal of what has been installed so a failure part-way through
        // can be undone, newest first, instead of leaving the root in a
        // half-installed state.
        let mut journal: Vec<Undo> = Vec::new();

        // Fetch everything first, in parallel. Downloads are the slow part
        // of an install and the only part that parallelises well; doing
        // them up front also means a network failure surfaces before any
        // package is written to the target, so there is nothing to roll
        // back yet.
        self.prefetch(&plan.packages)?;

        let installing = crate::progress::Progress::new("install", plan.packages.len());

        for package in &plan.packages {
            match self.install_package(package) {
                Ok(undo) => {
                    installing.advance(0);

                    journal.push(undo);
                }
                Err(error) => {
                    let rolled_back = journal.len();

                    installing.finish();

                    self.rollback(&mut journal);

                    return Err(error.context(format!(
                        "failed to install {} (rolled back {rolled_back} package(s))",
                        package.name
                    )));
                }
            }
        }

        installing.finish();

        Ok(())
    }

    /// Download every planned package into the cache, in parallel.
    ///
    /// A package that cannot be fetched aborts the install *before*
    /// anything is written, which is why this runs ahead of the extract
    /// loop: failing here leaves the target untouched instead of half
    /// populated and needing a rollback.
    fn prefetch(&self, packages: &[crate::package::Package]) -> anyhow::Result<()> {
        if packages.is_empty() {
            return Ok(());
        }

        // The backend is per-repository, and the cache is keyed by
        // checksum, so one backend per repository is enough: the fetcher
        // groups by repository internally.
        let mut by_repository: std::collections::BTreeMap<String, Vec<crate::package::Package>> =
            std::collections::BTreeMap::new();

        for package in packages {
            let repository = package.repository.clone().unwrap_or_default();

            by_repository.entry(repository).or_default().push(package.clone());
        }

        let parallelism = crate::cache::default_parallelism();
        let mut failures = Vec::new();

        for (repository, packages) in by_repository {
            let backend = ArchBackend::new(
                self.mirrorlist.clone(),
                repository,
                self.architecture.clone(),
            );

            let prefetcher = crate::cache::Prefetcher::new(backend, &self.system.root);

            failures.extend(prefetcher.fetch_all(&packages, parallelism));
        }

        if failures.is_empty() {
            return Ok(());
        }

        // Report every failure, not just the first: one broken mirror
        // usually breaks several packages and seeing them together is
        // what tells the user it is the mirror.
        let summary = failures
            .iter()
            .map(|(package, error)| format!("  {}: {error}", package.name))
            .collect::<Vec<_>>()
            .join("\n");

        anyhow::bail!(
            "could not download {} package(s); nothing was installed:\n{summary}",
            failures.len()
        )
    }

    /// Unwind a partially completed install, newest first.
    ///
    /// Packages that were upgraded carry their previous record, which is
    /// restored afterwards so the file list keeps describing what is
    /// actually on disk... as far as it can: the old *payload* is gone, so
    /// this restores bookkeeping, not files.
    fn rollback(&mut self, journal: &mut Vec<Undo>) {
        if journal.is_empty() {
            return;
        }

        println!("Rolling back {} installed package(s)...", journal.len());

        let mut remover = match crate::remove::Remover::new(self.system.root.clone()) {
            Ok(remover) => remover,
            Err(error) => {
                eprintln!("ERROR: could not start rollback: {error}");
                return;
            }
        };

        // Reverse order: a package installed later may depend on an
        // earlier one, so it must be removed first.
        while let Some(undo) = journal.pop() {
            if let Err(error) = remover.rollback(&undo.created) {
                eprintln!("warning: could not roll back {}: {error}", undo.created);
                continue;
            }

            // An upgrade replaced a previous version: put its record back so
            // `flush list` still reports the version that is on disk.
            if let Some(previous) = undo.previous {
                let mut database = match InstalledDatabase::load(&self.system.root) {
                    Ok(database) => database,
                    Err(error) => {
                        eprintln!(
                            "warning: could not restore record for {}: {error}",
                            previous.name
                        );
                        continue;
                    }
                };

                if let Err(error) = database.save(&self.system.root, previous) {
                    eprintln!("warning: could not restore record: {error}");
                }
            }

            println!("  rolled back {}", undo.created);
        }

        self.installed = InstalledDatabase::load(&self.system.root).unwrap_or_default();
    }

    fn install_package(&mut self, package: &Package) -> anyhow::Result<Undo> {
        let repository = package.repository.as_deref().ok_or_else(|| {
            anyhow::anyhow!("package {} has no repository provenance", package.name)
        })?;

        let previous = self.installed.get(&package.name).cloned();

        match &previous {
            Some(existing) if existing.version == package.version => {
                println!(
                    "Reinstalling {} {} (already installed)",
                    package.name, package.version
                );
            }
            Some(existing) => {
                println!(
                    "Upgrading {} {} -> {}",
                    package.name, existing.version, package.version
                );
            }
            None => println!("Installing {} {}", package.name, package.version),
        }

        let backend = ArchBackend::new(
            self.mirrorlist.clone(),
            repository,
            self.architecture.clone(),
        );

        let extracted = backend.install(&self.system.root, package)?;

        // Strip the files this version no longer ships (an upgrade that
        // drops a file would otherwise leave it behind, unowned).
        if let Some(existing) = &previous {
            remove_stale_files(&self.system.root, existing, &extracted.files);
        }

        let record =
            InstalledPackage::with_checksums(package, extracted.files, extracted.checksums);

        let file_count = record.files.len();

        self.installed.save(&self.system.root, record)?;

        println!(
            "Installed {} {} ({} files recorded)",
            package.name, package.version, file_count
        );

        Ok(Undo {
            created: package.name.clone(),
            previous,
        })
    }
}

/// What one successful package install needs in order to be undone.
struct Undo {
    /// Package name that was installed (its record can be forgotten).
    created: String,

    /// The record that was replaced, when this was an upgrade.
    previous: Option<InstalledPackage>,
}

/// Delete files the previously installed version owned but the new one
/// does not. Directories are left for the normal prune logic.
fn remove_stale_files(
    root: &crate::root::Root,
    previous: &InstalledPackage,
    current_files: &[String],
) {
    for path in &previous.files {
        if current_files.contains(path) {
            continue;
        }

        let target = root.join(path);

        match std::fs::remove_file(&target) {
            Ok(()) => println!("  removed stale file {path}"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("warning: could not remove stale file {path}: {error}"),
        }
    }
}

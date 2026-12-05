//! Turning `bootstrap.toml` into a *configured* system.
//!
//! The config names a kernel, an init system and a bootloader; this
//! module resolves those names against the synced catalog and installs
//! them, then does what a distribution's installer would do by hand:
//!
//! 1. write `[[bootstrap.files]]` (config that packages read),
//! 2. install the packages,
//! 3. write identity files and `/etc/fstab` ([`crate::system_config`]),
//! 4. write boot entries for the installed kernel ([`crate::bootloader`]),
//! 5. run `[[bootstrap.commands]]` inside the target
//!    ([`crate::chroot`]) - this is where `mkinitcpio -P` now runs
//!    instead of being printed as homework.
//!
//! What remains manual is only what is genuinely outside the target:
//! firmware NVRAM entries and the initial `passwd`.

use serde::{Deserialize, Serialize};

use crate::bootstrap::BootstrapConfig;
use crate::bootstrap_init::BootstrapSystem;
use crate::catalog::PackageCatalog;
use crate::install::Installer;
use crate::mirrorlist::MirrorList;
use crate::root::Root;
use crate::system_config::MountEntry;

/// What a bootstrap run did.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct BootstrapReport {
    pub system: String,
    pub architecture: String,
    pub kernel: String,
    pub init: String,
    pub bootloader: String,
    pub packages: Vec<String>,

    /// Which initramfs generator was installed, and therefore which
    /// command the checklist tells the user to run.
    #[serde(default)]
    pub initramfs: String,

    /// Package that provides the bootloader tooling.
    #[serde(default)]
    pub bootloader_package: String,

    /// Root-relative files written by the configuration step.
    #[serde(default)]
    pub configured: Vec<String>,

    /// Root-relative boot entry files written.
    #[serde(default)]
    pub boot_entries: Vec<String>,

    /// Declarative commands, and what happened to each.
    #[serde(default)]
    pub commands: Vec<String>,

    /// Steps that need the machine itself (firmware, passwords).
    #[serde(default)]
    pub manual: Vec<String>,
}

impl BootstrapReport {
    pub fn save(&self, root: &Root) -> anyhow::Result<std::path::PathBuf> {
        let path = root.systemplumber_config().join("bootstrap-state.toml");

        std::fs::write(&path, toml::to_string_pretty(self)?)?;

        Ok(path)
    }
}

pub struct Bootstrapper {
    root: Root,
    config: BootstrapConfig,
    catalog: PackageCatalog,
    mirrorlist: MirrorList,

    /// The partitions the target is mounted from, for `/etc/fstab`.
    ///
    /// Comes from `flush bootstrap --mount`, because only the user knows
    /// which device is which. Empty means "build a root directory", in
    /// which case an empty fstab is written.
    mounts: Vec<MountEntry>,

    /// Whether commands inside the target may run (`--chroot`-like
    /// behaviour, the default for a real bootstrap).
    allow_chroot: bool,

    /// Packages named on the command line, installed on top of the
    /// configured set - the `pacstrap [root] [packages...]` part.
    extra_packages: Vec<String>,
}

impl Bootstrapper {
    pub fn new(
        root: Root,
        config: BootstrapConfig,
        catalog: PackageCatalog,
        mirrorlist: MirrorList,
    ) -> Self {
        Self {
            root,
            config,
            catalog,
            mirrorlist,
            mounts: Vec::new(),
            allow_chroot: true,
            extra_packages: Vec::new(),
        }
    }

    /// Packages to install in addition to those the config names.
    ///
    /// `pacstrap root [packages...]` installs exactly what is asked for,
    /// and `base` when nothing is. Here the config always contributes
    /// its set (kernel, init, bootloader, `base`), and these are added:
    /// a bootstrap without a kernel is not a system, so dropping the
    /// configured set would be a footgun rather than a feature.
    pub fn with_extra_packages(mut self, packages: Vec<String>) -> Self {
        self.extra_packages = packages;

        self
    }

    /// Describe the partitions the target was mounted from.
    pub fn with_mounts(mut self, mounts: Vec<MountEntry>) -> Self {
        self.mounts = mounts;

        self
    }

    /// Whether `[[bootstrap.commands]]` may be executed inside the target.
    pub fn with_chroot(mut self, allow_chroot: bool) -> Self {
        self.allow_chroot = allow_chroot;

        self
    }

    /// Write every `[[bootstrap.files]]` entry into the target.
    ///
    /// Called twice: once before packages are installed (so a package
    /// that reads the file sees the intended content) and once after (so
    /// a package that *ships* the file does not silently restore its own
    /// version).
    fn write_declared_files(&self) -> anyhow::Result<()> {
        for file in &self.config.bootstrap.files {
            let path = self.root.join(&file.path);

            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }

            std::fs::write(&path, &file.content)?;

            // `mkinitcpio.conf` must stay readable by non-root; a
            // restrictive umask here would make it unreadable to the
            // tools that read it at boot.
            if let Some(mode) = &file.mode
                && let Ok(mode) = u32::from_str_radix(mode.trim_start_matches("0o"), 8)
            {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;

                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
                }
            }
        }

        Ok(())
    }

    /// The device fstab and boot entries describe the root as living on.
    fn root_device(&self) -> String {
        self.mounts
            .iter()
            .find(|entry| entry.mountpoint == "/")
            .map(|entry| entry.device.clone())
            .unwrap_or_else(|| format!("LABEL={}", self.config.system.hostname.to_uppercase()))
    }

    /// Resolve the packages named in the config without installing them.
    pub fn plan(&mut self) -> anyhow::Result<Vec<String>> {
        let mut resolved = Vec::new();

        for name in self.config.packages() {
            match self.catalog.find(&name)? {
                Some(_) => resolved.push(name),
                // `base` and the initramfs generator are load-bearing, so
                // a silent omission would produce an unbootable system.
                None => {
                    let required =
                        matches!(name.as_str(), "base" | "mkinitcpio" | "dracut" | "booster")
                            || name == self.config.kernel.package
                            || name == self.config.init_sys.provider;

                    if required {
                        anyhow::bail!(
                            "{name} is configured but not in the catalog; check `flush search {name}` or run `flush sync`"
                        );
                    }

                    println!("warning: {name} is configured but not in the catalog; skipping");
                }
            }
        }

        // Packages named on the command line. Unlike the configured set,
        // a missing one is a hard error: the user asked for it by name,
        // and silently installing something else is worse than stopping.
        for name in &self.extra_packages {
            match self.catalog.find(name)? {
                Some(_) => resolved.push(name.clone()),
                None => anyhow::bail!(
                    "{name} is not in the catalog; check `flush search {name}` or run `flush sync`"
                ),
            }
        }

        resolved.sort();
        resolved.dedup();

        Ok(resolved)
    }

    pub fn run(&mut self, dry_run: bool) -> anyhow::Result<BootstrapReport> {
        // Refuse an unusable configuration before downloading anything.
        let problems = self.config.validate();

        if !problems.is_empty() {
            anyhow::bail!(
                "bootstrap configuration is not usable:\n  {}",
                problems.join("\n  ")
            );
        }

        // Legitimate but surprising choices are reported, not refused.
        for warning in self.config.warnings() {
            eprintln!("warning: {warning}");
        }

        let packages = self.plan()?;

        let report = BootstrapReport {
            system: self.config.system.hostname.clone(),
            architecture: self.config.system.architecture.clone(),
            kernel: self.config.kernel.package.clone(),
            init: self.config.init_sys.provider.clone(),
            bootloader: self.config.bootloader.provider.clone(),
            packages: packages.clone(),
            initramfs: self.config.init_sys.initramfs.clone(),
            bootloader_package: self.config.bootloader.package.clone(),
            ..Default::default()
        };

        println!(
            "Bootstrap target: {} ({})",
            report.system, report.architecture
        );
        println!("  kernel:     {}", report.kernel);
        println!("  init:       {}", report.init);
        println!("  initramfs:  {}", report.initramfs);
        println!(
            "  bootloader: {} (via {})",
            report.bootloader, report.bootloader_package
        );

        if packages.is_empty() {
            anyhow::bail!(
                "none of the configured packages are in the catalog; run `flush sync` first"
            );
        }

        println!("  packages:   {}", packages.join(", "));

        if dry_run {
            println!("Dry run: nothing installed.");

            let mut planned = report;

            planned.configured.push("/etc/fstab".to_string());
            planned
                .boot_entries
                .push("<esp>/loader/entries/<entry>.conf".to_string());

            let steps = crate::chroot::run_steps(&self.root, &self.config, true)?;
            planned.commands = steps;

            self.print_summary(&planned);

            return Ok(planned);
        }

        // 1. Files the packages expect to find (an edited
        //    `mkinitcpio.conf` must exist before the package that reads
        //    it is installed, not after).
        self.write_declared_files()?;

        // 2. Packages.
        let system = BootstrapSystem::new(self.root.clone());

        let catalog = PackageCatalog::open(&self.root.package_db().join("packages.db"))?;

        let mut installer = Installer::new(system, catalog, self.mirrorlist.clone())
            .with_architecture(self.config.system.architecture.clone());

        // One resolution, one download batch: the whole set is fetched in
        // parallel and a shared dependency is resolved once.
        installer.install_names(&packages)?;

        // 2b. Declared files again.
        //
        // The extractor writes every file a package ships, and several
        // ship the same paths `[[bootstrap.files]]` replaces:
        // `mkinitcpio` ships `mkinitcpio.conf`, `mkinitcpio.d/*.preset`
        // and an `mkinitcpio` install hook. Installing the package after
        // step 1 therefore put the *package's* version back, and a live
        // image was built with the stock hook set - silently, because
        // nothing compares the two.
        //
        // Writing them again after installation makes the declared file
        // the final word, which is what it says it is.
        self.write_declared_files()?;

        // 3. `flush` itself, so the new system can install something.
        let itself = crate::selfinstall::install(&self.root, crate::selfinstall::version())?;

        println!();
        println!(
            "  installed {} ({} KiB{})",
            itself.binary,
            itself.bytes / 1024,
            if itself.pacman_record {
                ", registered with pacman"
            } else {
                ""
            }
        );

        // 4. Identity and fstab.
        let configured = crate::system_config::configure(&self.root, &self.config, &self.mounts)?;

        println!();
        for path in &configured.files {
            println!("  wrote {path}");
        }

        // 4. Boot entries for the kernel that was just installed.
        let entries = crate::bootloader::write(&self.root, &self.config, &self.root_device())?;

        println!();
        for path in &entries.files {
            println!("  boot entry {path}");
        }

        let mut report = report;

        report.configured = configured.files;
        report.boot_entries = entries.files;
        report.manual = entries.manual;

        // 5. Declarative commands and scripts, inside the target.
        report.commands = if !crate::chroot::can_run(&self.root) {
            vec![format!(
                "no /bin/sh in the target: skipped commands and scripts \
                 (install a base system, then re-run `flush bootstrap`)"
            )]
        } else if self.allow_chroot {
            let mut log = Vec::new();

            // `depmod` writes `modules.dep`, which `kmod`'s post_install
            // scriptlet would normally create. Without it nothing can
            // resolve a module by name - `mkinitcpio` then reports
            // "module not found" for every module it needs and fails.
            //
            // The kernel release is named explicitly: inside a chroot
            // `uname -r` is the *host's* kernel, so a bare `depmod -a`
            // looks for the host's module directory and fails.
            //
            // It runs before the user's commands so their initramfs step
            // has a usable module tree.
            if let Some(release) = crate::bootloader::kernel_release(&self.root)
                && (self.root.join("/usr/bin/depmod").exists()
                    || self.root.join("/bin/depmod").exists())
            {
                match crate::chroot::run(&self.root, &format!("depmod -a {release}"))? {
                    crate::chroot::Outcome::Ran => {
                        log.push(format!("ran `depmod -a {release}`"))
                    }
                    crate::chroot::Outcome::Skipped(reason) => {
                        log.push(format!("skipped `depmod`: {reason}"))
                    }
                    crate::chroot::Outcome::Failed { status } => {
                        log.push(format!("`depmod` failed (status {status})"))
                    }
                }
            }

            log.extend(crate::chroot::run_steps(&self.root, &self.config, false)?);

            log.extend(crate::chroot::run_scripts(&self.root, &self.config, false)?);

            log
        } else {
            vec!["commands and scripts not run (--no-chroot)".to_string()]
        };

        // `passwd` needs a terminal; everything else is done.
        report
            .manual
            .push("passwd root (needs a terminal)".to_string());

        let path = report.save(&self.root)?;

        println!("\nBootstrap state written to {}", path.display());

        self.print_summary(&report);

        Ok(report)
    }

    /// What was done, and the few things only the machine itself can do.
    fn print_summary(&self, report: &BootstrapReport) {
        let line = "=".repeat(72);

        println!();
        println!("{line}");
        println!(" BOOTSTRAP SUMMARY");
        println!("{line}");
        println!();
        println!("Configured files:");
        for path in &report.configured {
            println!("  {path}");
        }

        println!();
        println!("Boot entries:");
        for path in &report.boot_entries {
            println!("  {path}");
        }

        if !report.commands.is_empty() {
            println!();
            println!("Commands:");
            for step in &report.commands {
                println!("  {step}");
            }
        }

        println!();
        println!("Still to do on the machine itself:");
        for step in &report.manual {
            println!("  {step}");
        }

        println!();
        println!("Build media from this root with:");
        println!(
            "  flush -r {} image -o {}.iso --format iso",
            self.root.path().display(),
            report.system
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    use crate::database::PackageDatabase;
    use crate::package::Package;
    use crate::root::Root;

    /// A catalog holding exactly the named packages.
    fn catalog_with(directory: &Path, names: &[&str]) -> PackageCatalog {
        let path = directory.join("packages.db");
        let mut database = PackageDatabase::new();

        for name in names {
            database.upsert(Package {
                name: (*name).to_string(),
                version: "1.0-1".to_string(),
                architecture: "x86_64".to_string(),
                description: String::new(),
                dependencies: Vec::new(),
                repository: Some("core".to_string()),
                filename: Some(format!("{name}-1.0-1-x86_64.pkg.tar.zst")),
                checksum: None,
                provides: Vec::new(),
            });
        }

        database.save(&path).unwrap();

        PackageCatalog::open(&path).unwrap()
    }

    fn bootstrapper(directory: &Path, names: &[&str]) -> Bootstrapper {
        let root = Root::new(&directory.join("root"));

        std::fs::create_dir_all(root.path()).unwrap();

        let config = BootstrapConfig::default();

        Bootstrapper::new(
            root,
            config,
            catalog_with(directory, names),
            MirrorList {
                prefer: Default::default(),
                timeout: 10,
                retries: 3,
                layout: Default::default(),
                database_template: None,
                package_template: None,
                parser: "arch".to_string(),
                architecture: None,
                mirrors: Vec::new(),
            },
        )
    }

    fn tempdir() -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "systemplumber-bootstrap-run-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        std::fs::create_dir_all(&directory).unwrap();

        directory
    }

    /// Regression: a package that *ships* `/etc/mkinitcpio.conf` used to
    /// put its own version back after `[[bootstrap.files]]` had written
    /// the declared one. The live image was then built from the stock
    /// Arch hook set (`base udev ... autodetect ... fsck`) and never ran
    /// `sysplumber-live`, so it booted `root=` and found nothing.
    #[test]
    fn declared_files_survive_package_installation() {
        let directory = tempdir();
        let bootstrapper = bootstrapper(&directory, &[]);

        std::fs::create_dir_all(bootstrapper.root.join("/etc")).unwrap();

        // The declared content.
        let declared = "HOOKS=(base systemd modconf block sysplumber-live)\n";

        let mut config = BootstrapConfig::default();
        config.bootstrap.files.push(crate::bootstrap::FileSpec {
            path: "/etc/mkinitcpio.conf".to_string(),
            content: declared.to_string(),
            mode: None,
        });

        let bootstrapper = Bootstrapper { config, ..bootstrapper };

        // Simulate a package installing its own copy between the two
        // passes.
        bootstrapper.write_declared_files().unwrap();

        std::fs::write(
            bootstrapper.root.join("/etc/mkinitcpio.conf"),
            "HOOKS=(base udev autodetect microcode modconf kms fsck)\n",
        )
        .unwrap();

        bootstrapper.write_declared_files().unwrap();

        let written =
            std::fs::read_to_string(bootstrapper.root.join("/etc/mkinitcpio.conf")).unwrap();

        assert_eq!(written, declared, "the declared file must be the last word");

        std::fs::remove_dir_all(&directory).unwrap();
    }

    /// `pacstrap root [packages...]`: a package named on the command line
    /// is installed in addition to the configured set.
    #[test]
    fn named_packages_are_added_to_the_configured_set() {
        let directory = tempdir();

        let mut bootstrapper = bootstrapper(&directory, &["base", "systemd", "util-linux", "linux", "mkinitcpio", "efibootmgr", "vim"])
            .with_extra_packages(vec!["vim".to_string()]);

        let plan = bootstrapper.plan().unwrap();

        assert!(plan.contains(&"vim".to_string()), "{plan:?}");
        // Still includes what makes the system bootable.
        assert!(plan.contains(&"linux".to_string()), "{plan:?}");

        std::fs::remove_dir_all(&directory).unwrap();
    }

    /// A package the user named explicitly must never be skipped: the
    /// configured set logs a warning and carries on, but a named package
    /// is that specific user's request.
    #[test]
    fn a_named_package_missing_from_the_catalog_is_an_error() {
        let directory = tempdir();

        let mut bootstrapper =
            bootstrapper(&directory, &["base", "systemd", "util-linux", "linux", "mkinitcpio", "efibootmgr"])
                .with_extra_packages(vec!["not-a-package".to_string()]);

        let error = bootstrapper.plan().unwrap_err().to_string();

        assert!(error.contains("not-a-package"), "{error}");
        assert!(error.contains("flush sync"), "the error must say how to fix it: {error}");

        std::fs::remove_dir_all(&directory).unwrap();
    }

    /// Naming nothing installs the configured set, which includes `base`
    /// - the same default `pacstrap` has.
    #[test]
    fn naming_nothing_installs_the_configured_base() {
        let directory = tempdir();

        let mut bootstrapper =
            bootstrapper(&directory, &["base", "systemd", "util-linux", "linux", "mkinitcpio", "efibootmgr"]);

        let plan = bootstrapper.plan().unwrap();

        assert!(plan.contains(&"base".to_string()), "{plan:?}");

        std::fs::remove_dir_all(&directory).unwrap();
    }

    /// A command-line package that is also in the config is installed
    /// once, not twice.
    #[test]
    fn a_package_named_twice_is_installed_once() {
        let directory = tempdir();

        let mut bootstrapper = bootstrapper(
            &directory,
            &["base", "systemd", "util-linux", "linux", "mkinitcpio", "efibootmgr", "vim"],
        )
        .with_extra_packages(vec!["vim".to_string(), "vim".to_string()]);

        let plan = bootstrapper.plan().unwrap();

        assert_eq!(plan.iter().filter(|name| *name == "vim").count(), 1, "{plan:?}");

        std::fs::remove_dir_all(&directory).unwrap();
    }
}

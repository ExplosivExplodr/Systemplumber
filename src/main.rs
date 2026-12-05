use std::path::PathBuf;

use clap::{Parser, Subcommand};

mod backends;
mod bootloader;
mod bootstrap;
mod bootstrap_init;
mod bootstrap_run;
mod cache;
mod catalog;
mod chroot;
mod database;
mod dependency;
mod image;
mod install;
mod live_hook;
mod installed;
mod mirror;
mod mirror_selector;
mod mirrorlist;
mod package;
mod parsers;
mod progress;
mod remove;
mod repositories;
mod root;
mod selfinstall;
mod sync;
mod system_config;
mod update;
mod version;

use bootstrap::BootstrapConfig;
use root::Root;
use sync::Sync;

#[derive(Parser, Debug)]
#[command(
    name = "flush",
    version,
    about = "SystemPlumber — a configurable Linux package and system manager"
)]
struct Cli {
    /// Target filesystem root
    #[arg(long, short = 'r', global = true)]
    root: Option<PathBuf>,

    /// Run a command line inside the target root (chroot with /proc,
    /// /sys and /dev mounted), e.g. `flush -r /mnt --chroot 'mkinitcpio -P'`
    #[arg(long, global = true, value_name = "COMMAND")]
    chroot: Option<String>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Build or configure a Linux system
    ///
    /// Like `pacstrap`: the configuration in bootstrap.toml decides the
    /// kernel, init system and bootloader, and any packages named here are
    /// installed on top. With no packages, the configured set (which
    /// includes `base`) is installed.
    Bootstrap {
        /// Packages to install in addition to the configured ones.
        /// Like `pacstrap`, naming none installs the configured set.
        packages: Vec<String>,

        /// Show what would be installed without installing it
        #[arg(long)]
        dry_run: bool,

        /// A partition the target is mounted from, as
        /// DEVICE:MOUNTPOINT:\[FSTYPE\] (repeatable). Used for /etc/fstab
        /// and for the root= kernel parameter, e.g.
        /// --mount /dev/sda2:/:ext4 --mount /dev/sda1:/efi:vfat
        #[arg(long = "mount", value_name = "DEVICE:MOUNTPOINT[:FSTYPE]")]
        mounts: Vec<String>,

        /// Do not run [[bootstrap.commands]] inside the target (useful
        /// when building a root directory you cannot chroot into)
        #[arg(long)]
        no_chroot: bool,

        #[command(subcommand)]
        command: Option<BootstrapCommand>,
    },

    /// Install packages
    Install {
        /// Packages to install
        packages: Vec<String>,
    },

    /// Remove packages
    Remove {
        /// Packages to remove
        packages: Vec<String>,

        /// Remove even if another installed package depends on it
        #[arg(long)]
        ignore_dependents: bool,

        /// Delete files even if they were modified after installation
        #[arg(long)]
        force: bool,
    },

    /// Upgrade installed packages to the versions in the catalog
    Update {
        /// Only consider these packages
        packages: Vec<String>,

        /// Show what would be upgraded without installing anything
        #[arg(long)]
        dry_run: bool,
    },

    /// Synchronize package metadata
    Sync,

    /// Search for packages
    Search {
        /// Search query
        query: String,
    },

    /// List installed packages
    List,

    /// Adopt packages from another package manager
    Adopt,

    /// Declarative system management
    Forge,

    /// Build bootable media (ISO or disk image) from a bootstrapped root
    Image {
        /// Output file
        #[arg(long, short = 'o', value_name = "PATH")]
        output: PathBuf,

        /// iso: hybrid UEFI/BIOS CD image; raw: partitioned disk image;
        /// live: squashfs root on an ISO, writable overlay, flush included
        #[arg(long, default_value = "iso")]
        format: String,

        /// Volume label / filesystem label (default: hostname, upper-cased)
        #[arg(long)]
        label: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum BootstrapCommand {
    /// Configure the bootstrap system
    Config {
        /// Reset configuration to SystemPlumber defaults
        #[arg(long)]
        default: bool,

        /// Set a configuration value (repeatable: pass --set once per key)
        #[arg(long, value_name = "KEY=VALUE", action = clap::ArgAction::Append)]
        set: Option<Vec<String>>,
    },
}

fn main() {
    let cli = Cli::parse();

    let root = cli.root.map(Root::new).unwrap_or_else(Root::host);

    // `--chroot` is a mode of its own: it must not create a layout (the
    // target is whatever the user mounted) and it must not silently
    // succeed when nothing was set up.
    if let Some(command) = cli.chroot {
        match chroot::run(&root, &command) {
            Ok(chroot::Outcome::Ran) => {}

            Ok(chroot::Outcome::Skipped(reason)) => {
                eprintln!("ERROR: {reason}");
                std::process::exit(1);
            }

            Ok(chroot::Outcome::Failed { status, .. }) => {
                std::process::exit(status);
            }

            Err(error) => {
                eprintln!("ERROR: {error:#}");
                std::process::exit(1);
            }
        }

        return;
    }

    // Commands are routinely pointed at an empty directory (chroot
    // builds). Creating the standard layout up front means no command
    // has to guess whether `etc/systemplumber` or `var/lib/systemplumber`
    // already exists.
    if let Err(error) = root.create_layout() {
        eprintln!(
            "ERROR: failed to create directory layout under {}: {error}",
            root.path().display()
        );
        std::process::exit(1);
    }

    match cli.command {
        Some(Commands::Bootstrap {
            packages,
            dry_run,
            mounts,
            no_chroot,
            command,
        }) => match command {
            Some(BootstrapCommand::Config {
                default: true,
                set: None,
            }) => {
                let config = BootstrapConfig::default();
                let path = root.bootstrap_config();

                match config.save(&path) {
                    Ok(()) => {
                        println!("Reset bootstrap configuration.");
                        println!("Written to: {}", path.display());
                    }

                    Err(error) => {
                        eprintln!("ERROR: failed to save bootstrap configuration: {error:#}");
                        std::process::exit(1);
                    }
                }
            }
            Some(BootstrapCommand::Config {
                default: false,
                set: None,
            }) => {
                let path = root.bootstrap_config();

                match BootstrapConfig::load(&path) {
                    Ok(config) => {
                        println!("{config:#?}");
                    }

                    Err(error) => {
                        eprintln!("ERROR: failed to load bootstrap configuration: {error:#}");
                        std::process::exit(1);
                    }
                }
            }

            Some(BootstrapCommand::Config {
                default,
                set: Some(values),
            }) => {
                if default {
                    eprintln!("ERROR: --default and --set cannot be used together");
                    std::process::exit(1);
                }

                let path = root.bootstrap_config();

                // `--set` on a system that was never configured should
                // start from the defaults rather than fail; writing the
                // result reproduces what `--default` would have created.
                let mut config = if path.exists() {
                    match BootstrapConfig::load(&path) {
                        Ok(config) => config,

                        Err(error) => {
                            eprintln!("ERROR: failed to load bootstrap configuration: {error:#}");
                            std::process::exit(1);
                        }
                    }
                } else {
                    BootstrapConfig::default()
                };

                // Apply every --set before saving, so a typo in the
                // second key does not leave the first one persisted.
                let mut applied = Vec::new();

                for value in &values {
                    // An empty *value* is meaningful: `bootloader.package=`
                    // is how a key is cleared, and `init_sys.initramfs=`
                    // is how a generator is opted out of. Only a missing
                    // key or the `=` itself is a usage error.
                    let (key, new_value) = match value.split_once('=') {
                        Some((key, new_value)) if !key.is_empty() => (key, new_value),

                        _ => {
                            eprintln!("ERROR: --set must use KEY=VALUE format (got '{value}')");
                            std::process::exit(1);
                        }
                    };

                    if let Err(error) = config.set(key, new_value) {
                        eprintln!("ERROR: {error:#}");
                        std::process::exit(1);
                    }

                    applied.push(key);
                }

                match config.save(&path) {
                    Ok(()) => {
                        println!("Updated: {}", applied.join(", "));
                        println!("Written to: {}", path.display());
                    }

                    Err(error) => {
                        eprintln!("ERROR: failed to save bootstrap configuration: {error:#}");
                        std::process::exit(1);
                    }
                }
            }
            None => {
                let config_path = root.bootstrap_config();

                let config = if config_path.exists() {
                    match BootstrapConfig::load(&config_path) {
                        Ok(config) => config,
                        Err(error) => {
                            eprintln!("ERROR: failed to load bootstrap configuration: {error:#}");
                            std::process::exit(1);
                        }
                    }
                } else {
                    let config = BootstrapConfig::default();

                    if let Err(error) = config.save(&config_path) {
                        eprintln!("ERROR: failed to save bootstrap configuration: {error:#}");
                        std::process::exit(1);
                    }

                    println!(
                        "No configuration found; wrote defaults to {}",
                        config_path.display()
                    );

                    config
                };

                let catalog =
                    match catalog::PackageCatalog::open(&root.package_db().join("packages.db")) {
                        Ok(catalog) => catalog,
                        Err(error) => {
                            eprintln!("ERROR: failed to open package catalog: {error:#}");
                            std::process::exit(1);
                        }
                    };

                let mirrorlist = match mirrorlist::MirrorList::load_for(&root) {
                    Ok(mirrorlist) => mirrorlist,
                    Err(error) => {
                        eprintln!("ERROR: failed to load mirrorlist: {error:#}");
                        std::process::exit(1);
                    }
                };

                let mut bootstrapper =
                    bootstrap_run::Bootstrapper::new(root.clone(), config, catalog, mirrorlist)
                        .with_chroot(!no_chroot)
                        .with_extra_packages(packages.clone());

                let mut partition_table = Vec::new();

                for specification in &mounts {
                    match system_config::parse_mount(specification) {
                        Ok(entry) => partition_table.push(entry),

                        Err(error) => {
                            eprintln!("ERROR: {error:#}");
                            std::process::exit(1);
                        }
                    }
                }

                if partition_table.is_empty() && !mounts.is_empty() {
                    eprintln!("ERROR: no --mount entries could be parsed");
                    std::process::exit(1);
                }

                bootstrapper = bootstrapper.with_mounts(partition_table);

                if let Err(error) = bootstrapper.run(dry_run) {
                    eprintln!("ERROR: bootstrap failed: {error:#}");
                    std::process::exit(1);
                }
            }
        },
        Some(Commands::Install { packages }) => {
            let database_path = root.package_db().join("packages.db");

            let catalog = match catalog::PackageCatalog::open(&database_path) {
                Ok(catalog) => catalog,
                Err(error) => {
                    eprintln!("ERROR: failed to open package catalog: {error:#}");
                    std::process::exit(1);
                }
            };

            let mirrorlist = match mirrorlist::MirrorList::load_for(&root) {
                Ok(mirrorlist) => mirrorlist,
                Err(error) => {
                    eprintln!("ERROR: failed to load mirrorlist: {error:#}");
                    std::process::exit(1);
                }
            };

            let system = bootstrap_init::BootstrapSystem::new(root.clone());

            // Honour the configured target architecture when one exists;
            // the catalog itself is architecture-tagged per mirror.
            let architecture = BootstrapConfig::load(&root.bootstrap_config())
                .map(|config| config.system.architecture)
                .unwrap_or_else(|_| "x86_64".to_string());

            let mut installer = install::Installer::new(system, catalog, mirrorlist)
                .with_architecture(architecture);

            for package in packages {
                if let Err(error) = installer.install(&package) {
                    // `Installer::install` already names the package and
                    // reports the rollback, so do not repeat it here.
                    eprintln!("ERROR: {error:#}");
                    std::process::exit(1);
                }
            }
        }
        Some(Commands::Remove {
            packages,
            ignore_dependents,
            force,
        }) => {
            let mut remover = match remove::Remover::new(root.clone()) {
                Ok(remover) => remover.force(force),
                Err(error) => {
                    eprintln!("ERROR: failed to load installation records: {error:#}");
                    std::process::exit(1);
                }
            };

            if let Err(error) = remover.remove(&packages, ignore_dependents) {
                eprintln!("ERROR: {error:#}");
                std::process::exit(1);
            }
        }

        Some(Commands::Update { packages, dry_run }) => {
            let database_path = root.package_db().join("packages.db");

            let catalog = match catalog::PackageCatalog::open(&database_path) {
                Ok(catalog) => catalog,
                Err(error) => {
                    eprintln!("ERROR: failed to open package catalog: {error:#}");
                    std::process::exit(1);
                }
            };

            let mirrorlist = match mirrorlist::MirrorList::load_for(&root) {
                Ok(mirrorlist) => mirrorlist,
                Err(error) => {
                    eprintln!("ERROR: failed to load mirrorlist: {error:#}");
                    std::process::exit(1);
                }
            };

            let mut updater = update::Updater::new(root.clone(), catalog, mirrorlist);

            let only = if packages.is_empty() {
                None
            } else {
                Some(packages.as_slice())
            };

            if let Err(error) = updater.run(only, dry_run) {
                eprintln!("ERROR: update failed: {error:#}");
                std::process::exit(1);
            }
        }
        Some(Commands::Search { query }) => {
            let database_path = root.package_db().join("packages.db");

            let mut catalog = match catalog::PackageCatalog::open(&database_path) {
                Ok(catalog) => catalog,
                Err(error) => {
                    eprintln!("ERROR: failed to open package database: {error:#}");
                    std::process::exit(1);
                }
            };

            match catalog.search(&query) {
                Ok(packages) => {
                    if packages.is_empty() {
                        println!("No packages matching '{query}'.");
                    } else {
                        for package in packages {
                            println!(
                                "{} {} [{}] - {}",
                                package.name,
                                package.version,
                                package.architecture,
                                package.description
                            );
                            if let Some(filename) = &package.filename {
                                println!("  payload: {}", filename);
                            }

                            if let Some(checksum) = &package.checksum {
                                println!("  sha256: {}", checksum);
                            }
                        }
                    }
                }

                Err(error) => {
                    eprintln!("ERROR: package catalog search failed: {error:#}");
                    std::process::exit(1);
                }
            }
        }
        Some(Commands::List) => {
            // `list` reports what is installed in the target root, which is
            // the installation records - not the synced catalog of what the
            // repositories offer (that is `search`).
            let installed = match installed::InstalledDatabase::load(&root) {
                Ok(installed) => installed,
                Err(error) => {
                    eprintln!("ERROR: failed to load installation records: {error:#}");
                    std::process::exit(1);
                }
            };

            if installed.packages.is_empty() {
                println!("No packages installed.");
            } else {
                for package in installed.packages.values() {
                    let repository = package.repository.as_deref().unwrap_or("-");

                    println!(
                        "{} {} [{}] ({})",
                        package.name, package.version, package.architecture, repository
                    );
                }

                println!("\n{} package(s) installed.", installed.packages.len());
            }
        }

        Some(Commands::Adopt) => {
            println!("adopt");
            println!("root: {}", root.path().display());
        }

        Some(Commands::Forge) => {
            println!("forge");
            println!("root: {}", root.path().display());
        }
        Some(Commands::Image {
            output,
            format,
            label,
        }) => {
            let format = match image::Format::parse(&format) {
                Ok(format) => format,

                Err(error) => {
                    eprintln!("ERROR: {error:#}");
                    std::process::exit(1);
                }
            };

            let mut spec = match image::Spec::from_config(root.clone(), output, format) {
                Ok(spec) => spec,

                Err(error) => {
                    eprintln!("ERROR: {error:#}");
                    std::process::exit(1);
                }
            };

            if let Some(label) = label {
                spec.label = label;
            }

            if let Err(error) = image::build(&spec) {
                eprintln!("ERROR: image build failed: {error:#}");
                std::process::exit(1);
            }
        }
        Some(Commands::Sync) => {
            let sync = Sync::new(root);

            if let Err(error) = sync.run() {
                eprintln!("ERROR: sync failed: {error:#}");
                std::process::exit(1);
            }
        }
        None => {
            println!("SystemPlumber: flush");
            println!("Run `flush --help` for usage.");
        }
    }
}

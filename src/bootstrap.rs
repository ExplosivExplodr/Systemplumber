//! `bootstrap.toml` - what a target system should contain.
//!
//! One section per concern, so a power user can describe a whole install
//! from a single file:
//!
//! ```toml
//! [system]
//! hostname = "plumber"
//! architecture = "x86_64"
//! timezone = "Europe/Berlin"   # -> /etc/localtime
//! locale = "en_US.UTF-8"       # -> /etc/locale.conf
//! keymap = "us"                # -> /etc/vconsole.conf
//! include_base_packages = true
//!
//! [kernel]
//! package = "linux"        # or linux-zen, linux-lts, ...
//! provider = "arch"        # who builds the kernel (informational)
//!
//! [init_sys]
//! provider = "systemd"     # the init system (PID 1)
//! initramfs = "mkinitcpio" # mkinitcpio | dracut | booster
//!
//! [bootloader]
//! provider = "systemd-boot" # systemd-boot | grub
//! package = "efibootmgr"    # the package that registers boot entries
//! esp = "/efi"              # where the target mounts its ESP
//! kernel_options = "rw quiet"
//!
//! [additional_packages]
//! install = ["vim", "git", "networkmanager"]
//!
//! # Steps `flush` performs itself, in order. This is the declarative
//! # replacement for hand-written install scripts; `flush image` replays
//! # the same list when it builds media.
//! [[bootstrap.files]]      # written before packages are installed
//! path = "/etc/mkinitcpio.conf"
//! content = "HOOKS=(...) "
//!
//! [[bootstrap.commands]]   # run inside the target (needs `--chroot`)
//! command = "mkinitcpio -P"
//! ```

use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BootstrapConfig {
    #[serde(default)]
    pub system: SystemConfig,

    #[serde(default)]
    pub kernel: KernelConfig,

    /// The init system and the tool that builds its initramfs.
    #[serde(default, alias = "init")]
    pub init_sys: InitSystemConfig,

    #[serde(default)]
    pub bootloader: BootloaderConfig,

    #[serde(default)]
    pub additional_packages: AdditionalPackages,

    /// Declarative post-install steps; see the module docs.
    #[serde(default)]
    pub bootstrap: BootstrapSteps,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemConfig {
    #[serde(default = "default_hostname")]
    pub hostname: String,

    /// Target architecture. Packages explicitly built for another
    /// architecture are rejected, and 32-bit compat libraries
    /// (`lib32-*`) are not allowed to satisfy software capabilities.
    #[serde(default = "default_architecture")]
    pub architecture: String,

    /// Install the `base` package set first. Effectively required for a
    /// usable system; exposed because a power user may have a reason.
    #[serde(default = "default_true")]
    pub include_base_packages: bool,

    /// IANA timezone name, e.g. `Europe/Berlin`. Used verbatim as the
    /// `/usr/share/zoneinfo/` path that `/etc/localtime` points at.
    #[serde(default = "default_timezone")]
    pub timezone: String,

    /// Locale written to `/etc/locale.conf` and enabled in
    /// `/etc/locale.gen`.
    #[serde(default = "default_locale")]
    pub locale: String,

    /// Console keymap for `/etc/vconsole.conf`.
    #[serde(default = "default_keymap")]
    pub keymap: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KernelConfig {
    /// Which kernel package to install.
    #[serde(default = "default_kernel_package")]
    pub package: String,

    /// Who builds the kernel; informational, shown in the checklist.
    #[serde(default = "default_kernel_provider")]
    pub provider: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InitSystemConfig {
    /// The init system (PID 1).
    #[serde(default = "default_init_provider")]
    pub provider: String,

    /// Which initramfs generator to install. This matters because
    /// several packages satisfy the kernel's virtual `initramfs`
    /// dependency, and without an explicit choice the resolver picks one
    /// silently - leaving the user with a command that does not exist.
    #[serde(default = "default_initramfs")]
    pub initramfs: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BootloaderConfig {
    /// The bootloader the user intends to use. Describes intent only
    /// (`systemd-boot` is not a package) and is echoed in the checklist.
    #[serde(default = "default_bootloader_provider")]
    pub provider: String,

    /// The package that installs bootloader tooling: `systemd-boot`
    /// ships inside `systemd`, so `efibootmgr` is what actually
    /// registers a boot entry.
    #[serde(default = "default_bootloader_package")]
    pub package: String,

    /// Where the installed system *mounts* its EFI system partition,
    /// relative to the target root. Boot entries are written there, so a
    /// mounted drive boots without manual editing.
    #[serde(default = "default_esp")]
    pub esp: String,

    /// Extra kernel parameters for the generated boot entry.
    #[serde(default = "default_kernel_options")]
    pub kernel_options: String,
}

/// Declarative post-install steps.
///
/// These are plain data, not scripts: `flush` interprets them, so a
/// hand-written install script is never needed and the same list can be
/// replayed by the image builder.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BootstrapSteps {
    /// Files to write into the target before packages are installed, so
    /// a package config is never edited after extraction.
    ///
    /// Empty lists are omitted when writing: a config that says
    /// `chroot-script = []` cannot later be given a
    /// `[[bootstrap.chroot-script]]` table (TOML forbids defining the
    /// same key as both an array and a table), which is exactly what a
    /// user adding their first script would do.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileSpec>,

    /// Commands to run inside the target after installation, in order.
    /// Needs a runnable target (see `flush --chroot`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<CommandSpec>,

    /// Commands whose failure is acceptable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional_commands: Vec<String>,

    /// Scripts run inside the target, after everything above.
    ///
    /// A `[[chroot-script]]` holds a whole shell script rather than a
    /// single command line, which is what initramfs generators,
    /// `locale-gen` and bootloader configuration actually need
    /// (conditionals, loops, reading the installed kernel release).
    /// `flush` writes each script into the target and runs it there, so
    /// the failure message can name the section instead of echoing a
    /// merged one-liner.
    #[serde(
        default,
        rename = "chroot-script",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub chroot_scripts: Vec<ScriptSpec>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileSpec {
    /// Absolute path inside the target root.
    pub path: String,

    #[serde(default)]
    pub content: String,

    /// Octal mode, e.g. `"0644"`. Defaults to the process umask result.
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandSpec {
    /// A command line, run through `/bin/sh -c` *inside* the target.
    pub command: String,

    /// Paths the command needs to exist in the target; used to explain
    /// why it was skipped rather than letting it fail cryptically.
    #[serde(default)]
    pub requires: Vec<String>,
}

/// One `[[chroot-script]]` entry.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScriptSpec {
    /// Shown in progress output and in failure messages.
    #[serde(default)]
    pub name: String,

    /// The script body, run with `/bin/sh -eu` inside the target.
    #[serde(default)]
    pub script: String,

    /// Paths the script needs in the target. A script with a missing
    /// requirement is skipped with an explanation rather than run and
    /// allowed to fail halfway through.
    #[serde(default)]
    pub requires: Vec<String>,

    /// Whether a failure stops the bootstrap. On by default: a script
    /// that did not do its job leaves an unbootable system behind, and
    /// silently continuing is how that goes unnoticed.
    #[serde(default = "default_true")]
    pub required: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AdditionalPackages {
    /// Extra packages installed after the base set.
    #[serde(default)]
    pub install: Vec<String>,
}

fn default_hostname() -> String {
    "systemplumber".into()
}

fn default_architecture() -> String {
    "x86_64".into()
}

fn default_true() -> bool {
    true
}

fn default_kernel_package() -> String {
    "linux".into()
}

fn default_kernel_provider() -> String {
    "arch".into()
}

fn default_init_provider() -> String {
    "systemd".into()
}

fn default_initramfs() -> String {
    "mkinitcpio".into()
}

fn default_bootloader_provider() -> String {
    "systemd-boot".into()
}

fn default_bootloader_package() -> String {
    "efibootmgr".into()
}

fn default_esp() -> String {
    "/efi".into()
}

fn default_kernel_options() -> String {
    "rw quiet".into()
}

fn default_timezone() -> String {
    "UTC".into()
}

fn default_locale() -> String {
    "en_US.UTF-8".into()
}

fn default_keymap() -> String {
    "us".into()
}

impl Default for SystemConfig {
    fn default() -> Self {
        Self {
            hostname: default_hostname(),
            architecture: default_architecture(),
            include_base_packages: true,
            timezone: default_timezone(),
            locale: default_locale(),
            keymap: default_keymap(),
        }
    }
}

impl Default for KernelConfig {
    fn default() -> Self {
        Self {
            package: default_kernel_package(),
            provider: default_kernel_provider(),
        }
    }
}

impl Default for InitSystemConfig {
    fn default() -> Self {
        Self {
            provider: default_init_provider(),
            initramfs: default_initramfs(),
        }
    }
}

impl Default for BootloaderConfig {
    fn default() -> Self {
        Self {
            provider: default_bootloader_provider(),
            package: default_bootloader_package(),
            esp: default_esp(),
            kernel_options: default_kernel_options(),
        }
    }
}

/// Initramfs generators `flush` knows how to tell the user to run.
/// Each one satisfies the kernel's virtual `initramfs` dependency.
pub const INITRAMFS_PROVIDERS: [&str; 3] = ["mkinitcpio", "dracut", "booster"];

/// Architectures `flush` recognises by name.
///
/// This is a hint list for error messages, not a whitelist: the tool is
/// meant to drive other distributions' mirrors too, and Debian says
/// `amd64` where Arch says `x86_64`. Anything shaped like an architecture
/// tag is accepted, and a wrong value fails later with the real reason
/// (a 404 on the repository index) instead of at validation time.
pub const KNOWN_ARCHITECTURES: [&str; 5] = ["x86_64", "aarch64", "riscv64", "i686", "armv7h"];

/// Whether `architecture` looks like a package architecture tag rather
/// than a typo: lower-case letters, digits, `_` and `-`.
pub fn is_architecture_name(architecture: &str) -> bool {
    architecture.len() >= 2
        && !architecture.starts_with('-')
        && architecture.chars().all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '_' | '-')
        })
}

impl BootstrapConfig {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let contents = std::fs::read_to_string(path)?;

        Ok(toml::from_str(&contents)?)
    }

    /// Write the configuration.
    ///
    /// `toml::to_string_pretty` cannot carry comments, and a generated
    /// file nobody can read is not a starting point - it is a puzzle.
    /// The template in [`BootstrapConfig::template`] documents every key
    /// in place, so `config --default` produces something that explains
    /// itself. It is a real configuration file: parsing it must give
    /// exactly the defaults, which `template_matches_the_defaults`
    /// enforces.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let contents = if *self == BootstrapConfig::default() {
            BootstrapConfig::template().to_string()
        } else {
            toml::to_string_pretty(self)?
        };

        std::fs::write(path, contents)?;

        Ok(())
    }

    /// The annotated starting configuration.
    pub fn template() -> &'static str {
        include_str!("bootstrap.template.toml")
    }

    /// Every `--set` key, for help output and error messages.
    pub fn keys() -> &'static [&'static str] {
        &[
            "system.hostname",
            "system.architecture",
            "system.include_base_packages",
            "system.timezone",
            "system.locale",
            "system.keymap",
            "kernel.package",
            "kernel.provider",
            "init_sys.provider",
            "init_sys.initramfs",
            "bootloader.provider",
            "bootloader.package",
            "bootloader.esp",
            "bootloader.kernel_options",
            "additional_packages.install",
        ]
    }

    pub fn set(&mut self, key: &str, value: &str) -> anyhow::Result<()> {
        match key {
            "system.hostname" => self.system.hostname = value.to_string(),
            "system.architecture" => self.system.architecture = value.to_string(),
            "system.include_base_packages" => {
                self.system.include_base_packages = parse_bool(key, value)?;
            }
            "system.timezone" => self.system.timezone = value.to_string(),
            "system.locale" => self.system.locale = value.to_string(),
            "system.keymap" => self.system.keymap = value.to_string(),

            "kernel.package" => self.kernel.package = value.to_string(),
            "kernel.provider" => self.kernel.provider = value.to_string(),

            "init_sys.provider" | "init.provider" => {
                self.init_sys.provider = value.to_string();
            }
            "init_sys.initramfs" | "init.initramfs" => {
                // Empty means "no generator": a valid choice for a root
                // that ships its initramfs in a package.
                if !value.is_empty() && !INITRAMFS_PROVIDERS.contains(&value) {
                    anyhow::bail!(
                        "unknown initramfs generator '{value}'; expected one of {}",
                        INITRAMFS_PROVIDERS.join(", ")
                    );
                }

                self.init_sys.initramfs = value.to_string();
            }

            "bootloader.provider" => self.bootloader.provider = value.to_string(),
            "bootloader.package" => self.bootloader.package = value.to_string(),
            "bootloader.esp" => self.bootloader.esp = value.to_string(),
            "bootloader.kernel_options" => self.bootloader.kernel_options = value.to_string(),

            "additional_packages.install" => {
                self.additional_packages.install = parse_list(value);
            }

            _ => {
                anyhow::bail!(
                    "unknown bootstrap configuration key: {key}\nknown keys:\n  {}",
                    BootstrapConfig::keys().join("\n  ")
                );
            }
        }

        Ok(())
    }

    /// Problems that would make the target unusable, reported before
    /// anything is downloaded.
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();

        if self.system.hostname.trim().is_empty() {
            problems.push("system.hostname is empty".to_string());
        }

        if self.system.architecture.trim().is_empty() {
            problems.push("system.architecture is empty".to_string());
        } else if !is_architecture_name(&self.system.architecture) {
            problems.push(format!(
                "system.architecture is '{}', which does not look like a package \
                 architecture (for example {})",
                self.system.architecture,
                KNOWN_ARCHITECTURES.join(", ")
            ));
        }

        if self.kernel.package.trim().is_empty() {
            problems.push("kernel.package is empty; the system would have no kernel".to_string());
        }

        if self.init_sys.provider.trim().is_empty() {
            problems.push("init_sys.provider is empty; the system would have no init".to_string());
        }

        if !INITRAMFS_PROVIDERS.contains(&self.init_sys.initramfs.as_str())
            && !self.init_sys.initramfs.is_empty()
        {
            problems.push(format!(
                "init_sys.initramfs is '{}', expected one of {} (or empty for none)",
                self.init_sys.initramfs,
                INITRAMFS_PROVIDERS.join(", ")
            ));
        }

        if !self.bootloader.esp.starts_with('/') {
            problems.push(format!(
                "bootloader.esp is '{}', expected an absolute path inside the target (for example /efi)",
                self.bootloader.esp
            ));
        }

        if self.bootloader.provider != "systemd-boot" && self.bootloader.provider != "grub" {
            problems.push(format!(
                "bootloader.provider is '{}', expected systemd-boot or grub",
                self.bootloader.provider
            ));
        }

        if self.system.timezone.trim().is_empty() || self.system.timezone.contains("..") {
            problems.push(
                "system.timezone must be a zone name such as UTC or Europe/Berlin".to_string(),
            );
        }

        for file in &self.bootstrap.files {
            if !file.path.starts_with('/') || file.path.contains("..") {
                problems.push(format!(
                    "bootstrap.files path '{}' must be absolute and stay inside the target",
                    file.path
                ));
            }
        }

        problems
    }

    /// Advisory notes: things that are legitimate but likely to surprise.
    ///
    /// Split from [`BootstrapConfig::validate`] because they must not
    /// stop a run. Building a deliberately minimal root without `base`
    /// is a real use case; refusing it would make the tool refuse
    /// something it should merely mention.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();

        if !self.system.include_base_packages {
            warnings.push(
                "system.include_base_packages is false: the result will not be a complete system"
                    .to_string(),
            );
        }

        if self.init_sys.initramfs.is_empty() {
            warnings.push(
                "init_sys.initramfs is empty: no initramfs will be generated, so a kernel \
                 that needs one will not boot"
                    .to_string(),
            );
        }

        warnings
    }

    /// Every package the config asks for, in install order.
    pub fn packages(&self) -> Vec<String> {
        let mut packages = Vec::new();

        if self.system.include_base_packages {
            packages.push("base".to_string());
        }

        // A system that has `/etc/fstab` and boot entries but no
        // `systemd-bootctl` or `lsblk` is not bootable in practice.
        // `systemd` may also be the init chosen below; dedup happens in
        // the bootstrapper.
        packages.push("systemd".to_string());
        packages.push("util-linux".to_string());

        packages.push(self.kernel.package.clone());
        packages.push(self.init_sys.provider.clone());

        // The kernel only depends on the virtual `initramfs` capability,
        // so name the generator explicitly to avoid the resolver picking
        // a different one than the user will be told to run.
        if !self.init_sys.initramfs.is_empty() {
            packages.push(self.init_sys.initramfs.clone());
        }

        if !self.bootloader.package.is_empty() {
            packages.push(self.bootloader.package.clone());
        }

        packages.extend(self.additional_packages.install.iter().cloned());

        packages
    }

    /// The boot entry name for `systemd-boot`: the default `linux`
    /// package keeps Arch's customary `arch` entry name; other kernels
    /// use their own name (`linux-lts` -> `lts`).
    pub fn boot_entry(&self) -> String {
        if self.kernel.package == "linux" {
            return "arch".to_string();
        }

        let name = self.kernel.package.trim_start_matches("linux-");

        if name.is_empty() {
            "arch".to_string()
        } else {
            name.rsplit('/').next().unwrap_or(name).to_string()
        }
    }
}

fn parse_bool(key: &str, value: &str) -> anyhow::Result<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" => Ok(true),
        "false" | "no" | "0" => Ok(false),
        _ => anyhow::bail!("{key} expects true or false, got '{value}'"),
    }
}

/// `vim,git` or `vim git` or `["vim","git"]` all become two entries.
fn parse_list(value: &str) -> Vec<String> {
    value
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split([',', ' '])
        .map(|item| item.trim().trim_matches('"').trim())
        .filter(|item| !item.is_empty())
        .map(|item| item.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_describe_a_complete_system() {
        let config = BootstrapConfig::default();

        assert_eq!(config.kernel.package, "linux");
        assert_eq!(config.init_sys.provider, "systemd");
        assert_eq!(config.init_sys.initramfs, "mkinitcpio");
        assert_eq!(config.bootloader.package, "efibootmgr");
        assert!(config.validate().is_empty(), "defaults must validate");

        let packages = config.packages();
        assert!(packages.contains(&"base".to_string()));
        assert!(packages.contains(&"linux".to_string()));
        assert!(packages.contains(&"mkinitcpio".to_string()));
        assert!(packages.contains(&"efibootmgr".to_string()));
    }

    #[test]
    fn parses_the_documented_sections() {
        let toml = r#"
[system]
hostname = "powerbox"
architecture = "x86_64"

[kernel]
package = "linux-zen"

[init_sys]
provider = "systemd"
initramfs = "dracut"

[bootloader]
provider = "grub"
package = "grub"

[additional_packages]
install = ["vim", "git"]
"#;

        let config: BootstrapConfig = toml::from_str(toml).expect("parses");

        assert_eq!(config.system.hostname, "powerbox");
        assert_eq!(config.kernel.package, "linux-zen");
        assert_eq!(config.init_sys.initramfs, "dracut");
        assert_eq!(config.bootloader.provider, "grub");
        assert_eq!(config.additional_packages.install, ["vim", "git"]);

        let packages = config.packages();
        assert!(packages.contains(&"linux-zen".to_string()));
        assert!(packages.contains(&"dracut".to_string()));
        assert!(packages.contains(&"vim".to_string()));
    }

    /// Old files used `[init]` and had no initramfs key; they must keep
    /// loading instead of breaking an existing configuration.
    #[test]
    fn old_config_files_still_load() {
        let toml = r#"
[system]
hostname = "legacy"
architecture = "x86_64"

[kernel]
provider = "systemplumber"
package = "linux"

[init]
provider = "systemd"

[bootloader]
provider = "systemd-boot"
"#;

        let config: BootstrapConfig = toml::from_str(toml).expect("legacy file parses");

        assert_eq!(config.system.hostname, "legacy");
        assert_eq!(config.init_sys.provider, "systemd");
        // Keys missing from an old file fall back to the defaults.
        assert_eq!(config.init_sys.initramfs, "mkinitcpio");
        assert_eq!(config.bootloader.package, "efibootmgr");
    }

    #[test]
    fn rejects_unknown_initramfs_generators() {
        let mut config = BootstrapConfig::default();

        assert!(config.set("init_sys.initramfs", "plymouth").is_err());
        assert!(config.set("init_sys.initramfs", "dracut").is_ok());
    }

    #[test]
    fn validation_catches_an_unusable_config() {
        let mut config = BootstrapConfig::default();

        config.set("kernel.package", "").unwrap();
        config.set("init_sys.provider", "").unwrap();

        let problems = config.validate();

        assert!(
            problems.iter().any(|p| p.contains("no kernel")),
            "{problems:?}"
        );
        assert!(
            problems.iter().any(|p| p.contains("no init")),
            "{problems:?}"
        );
    }

    /// Building a deliberately minimal root is a real use case, so a
    /// missing `base` set is a warning, not a refusal. Refusing it would
    /// make the tool reject something legitimate.
    #[test]
    fn a_minimal_root_warns_but_is_allowed() {
        let mut config = BootstrapConfig::default();

        config.set("system.include_base_packages", "false").unwrap();
        config.set("init_sys.initramfs", "").unwrap();

        assert!(
            config.validate().is_empty(),
            "a minimal configuration must be usable: {:?}",
            config.validate()
        );

        let warnings = config.warnings();

        assert!(
            warnings.iter().any(|w| w.contains("include_base_packages")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("initramfs")),
            "{warnings:?}"
        );
    }

    /// An empty `initramfs` means "none"; a *wrong* one is still an
    /// error, because it would generate nothing and say nothing.
    #[test]
    fn a_bogus_initramfs_generator_is_still_rejected() {
        let mut config = BootstrapConfig::default();

        config.set("init_sys.initramfs", "plymouth").unwrap_err();

        config.init_sys.initramfs = "plymouth".to_string();

        assert!(
            config
                .validate()
                .iter()
                .any(|p| p.contains("init_sys.initramfs")),
            "{:?}",
            config.validate()
        );
    }

    #[test]
    fn set_accepts_lists_in_power_user_syntax() {
        for value in ["vim,git", "vim git", "[\"vim\", \"git\"]"] {
            let mut config = BootstrapConfig::default();
            config.set("additional_packages.install", value).unwrap();

            assert_eq!(
                config.additional_packages.install,
                ["vim", "git"],
                "{value:?}"
            );
        }
    }

    #[test]
    fn unknown_keys_list_the_valid_ones() {
        let mut config = BootstrapConfig::default();

        let error = config.set("kernel.nope", "x").unwrap_err().to_string();

        assert!(error.contains("init_sys.initramfs"), "{error}");
    }

    /// A complete description of a mounted drive: identity, boot entry
    /// and the declarative steps that used to need a shell script.
    #[test]
    fn a_full_description_parses() {
        let toml = r#"
[system]
hostname = "plumber"
timezone = "Europe/Berlin"
locale = "tr_TR.UTF-8"
keymap = "tr"

[bootloader]
provider = "grub"
esp = "/boot/efi"
kernel_options = "rw quiet splash"

[[bootstrap.files]]
path = "/etc/mkinitcpio.conf"
content = "HOOKS=(base udev)"

[[bootstrap.commands]]
command = "mkinitcpio -P"
requires = ["/usr/bin/mkinitcpio"]
"#;

        let config: BootstrapConfig = toml::from_str(toml).expect("parses");

        assert_eq!(config.system.timezone, "Europe/Berlin");
        assert_eq!(config.system.locale, "tr_TR.UTF-8");
        assert_eq!(config.bootloader.esp, "/boot/efi");
        assert_eq!(config.bootstrap.files[0].path, "/etc/mkinitcpio.conf");
        assert_eq!(config.bootstrap.commands[0].command, "mkinitcpio -P");
        assert_eq!(
            config.bootstrap.commands[0].requires,
            ["/usr/bin/mkinitcpio"]
        );
    }

    #[test]
    fn identity_files_are_written_only_for_sane_values() {
        let mut config = BootstrapConfig::default();

        config.set("system.timezone", "Europe/Berlin").unwrap();
        assert!(config.validate().is_empty());

        config.set("system.timezone", "../../etc/shadow").unwrap();
        assert!(
            config
                .validate()
                .iter()
                .any(|problem| problem.contains("system.timezone")),
            "a path traversal attempt must be rejected"
        );
    }

    /// `systemd` and `util-linux` are what make the generated fstab and
    /// boot entries usable, so they are part of every bootstrap.
    #[test]
    fn base_now_includes_systemd_and_util_linux() {
        let packages = BootstrapConfig::default().packages();

        assert!(packages.contains(&"systemd".to_string()));
        assert!(packages.contains(&"util-linux".to_string()));
    }

    #[test]
    fn boot_entry_names_follow_the_kernel() {
        let mut config = BootstrapConfig::default();
        assert_eq!(config.boot_entry(), "arch");

        config.set("kernel.package", "linux-lts").unwrap();
        assert_eq!(config.boot_entry(), "lts");

        config.set("kernel.package", "linux-zen").unwrap();
        assert_eq!(config.boot_entry(), "zen");
    }

    #[test]
    fn an_unsupported_bootloader_is_rejected() {
        let mut config = BootstrapConfig::default();

        config.set("bootloader.provider", "refind").unwrap();

        assert!(
            config
                .validate()
                .iter()
                .any(|problem| problem.contains("bootloader.provider"))
        );
    }

    /// The generated file is documentation *and* a configuration: if it
    /// parsed to anything but the defaults, `--default` would silently
    /// mean something else than it says.
    #[test]
    fn template_matches_the_defaults() {
        let parsed: BootstrapConfig =
            toml::from_str(BootstrapConfig::template()).expect("the template must parse");

        assert_eq!(parsed, BootstrapConfig::default());
    }

    /// And it must explain itself: every key gets a comment above it, so
    /// the file is useful to someone reading it for the first time.
    #[test]
    fn template_documents_every_key() {
        let template = BootstrapConfig::template();

        for key in BootstrapConfig::keys() {
            let short = key.rsplit('.').next().unwrap();

            assert!(
                template.contains(&format!("{short} = ")),
                "template does not set `{short}`"
            );

            // The line before the key assignment (allowing blank lines)
            // must be a comment.
            let lines: Vec<&str> = template.lines().collect();
            let index = lines
                .iter()
                .position(|line| line.trim_start().starts_with(&format!("{short} = ")))
                .unwrap_or_else(|| panic!("no assignment for {short}"));

            let documented = lines[..index]
                .iter()
                .rev()
                .find(|line| !line.trim().is_empty())
                .is_some_and(|line| line.trim_start().starts_with('#'));

            assert!(documented, "`{short}` has no comment above it");
        }
    }

    #[test]
    fn a_default_config_is_written_with_its_comments() {
        let directory = std::env::temp_dir().join(format!(
            "systemplumber-template-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        let path = directory.join("bootstrap.toml");

        BootstrapConfig::default().save(&path).unwrap();

        let written = std::fs::read_to_string(&path).unwrap();

        assert!(written.contains("# SystemPlumber bootstrap configuration"));
        assert_eq!(written, BootstrapConfig::template());

        // The defaults survive the round trip.
        assert_eq!(
            BootstrapConfig::load(&path).unwrap(),
            BootstrapConfig::default()
        );

        // A *modified* config is written as plain TOML, without the
        // template's defaults masquerading as the user's values.
        let mut changed = BootstrapConfig::default();
        changed.set("system.hostname", "plumber").unwrap();
        changed.save(&path).unwrap();

        let rewritten = std::fs::read_to_string(&path).unwrap();

        assert!(!rewritten.contains("# SystemPlumber bootstrap configuration"));
        assert!(rewritten.contains("hostname = \"plumber\""));

        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn chroot_scripts_parse_as_their_own_section() {
        let toml = r#"
[[bootstrap.chroot-script]]
name = "initramfs"
script = """
mkinitcpio -P
"""
requires = ["/usr/bin/mkinitcpio"]

[[bootstrap.chroot-script]]
name = "optional-thing"
script = "true"
required = false
"#;

        let config: BootstrapConfig = toml::from_str(toml).expect("parses");

        assert_eq!(config.bootstrap.chroot_scripts.len(), 2);

        let initramfs = &config.bootstrap.chroot_scripts[0];

        assert_eq!(initramfs.name, "initramfs");
        assert!(initramfs.script.contains("mkinitcpio -P"));
        assert!(initramfs.required, "scripts are required by default");
        assert_eq!(initramfs.requires, ["/usr/bin/mkinitcpio"]);

        assert!(!config.bootstrap.chroot_scripts[1].required);
    }

    /// Regression: `save` used to emit `chroot-script = []` inside
    /// `[bootstrap]`, and a user who then appended their first
    /// `[[bootstrap.chroot-script]]` got "duplicate key" - TOML forbids
    /// defining one key as both an array and a table. Empty step lists
    /// are omitted for that reason.
    #[test]
    fn a_saved_config_accepts_a_script_added_by_hand() {
        let mut config = BootstrapConfig::default();
        config.set("system.hostname", "plumber").unwrap();

        // Force the plain-TOML writer (the template is only used for an
        // untouched default).
        let saved = toml::to_string_pretty(&config).unwrap();

        assert!(
            !saved.contains("chroot-script ="),
            "an empty chroot-script array would block appending a table:\n{saved}"
        );

        let with_script =
            format!("{saved}\n[[bootstrap.chroot-script]]\nname = \"x\"\nscript = \"true\"\n");

        let parsed: BootstrapConfig =
            toml::from_str(&with_script).expect("a hand-added script must parse");

        assert_eq!(parsed.bootstrap.chroot_scripts.len(), 1);
        assert_eq!(parsed.bootstrap.chroot_scripts[0].name, "x");
    }

    /// The same must hold for the other step lists, since they are all
    /// tables in their `[[...]]` form.
    #[test]
    fn empty_step_lists_are_not_written() {
        let saved = toml::to_string_pretty(&BootstrapConfig::default()).unwrap();

        for key in [
            "files =",
            "commands =",
            "optional_commands =",
            "chroot-script =",
        ] {
            assert!(
                !saved.contains(key),
                "`{key}` should be omitted when empty:\n{saved}"
            );
        }
    }
}

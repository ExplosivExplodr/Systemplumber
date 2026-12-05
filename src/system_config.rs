//! Making an installed root *configured* rather than merely populated.
//!
//! `flush install` extracts packages; a system that boots also needs an
//! identity (`/etc/hostname`, `/etc/localtime`, locale), an `/etc/fstab`
//! that matches the drive it lives on, and a boot entry pointing at the
//! kernel that was installed. This module derives those from
//! `bootstrap.toml` - the configuration the user already wrote - instead
//! of asking them to retype it inside a chroot.
//!
//! Everything here is idempotent: re-running a bootstrap rewrites the
//! same content rather than appending to it.

use std::path::Path;

use crate::bootstrap::BootstrapConfig;
use crate::root::Root;

/// One `/etc/fstab` entry.
#[derive(Debug, Clone)]
pub struct MountEntry {
    /// Device as written to fstab: `LABEL=ARCH`, `UUID=8f7c...` or a
    /// plain `/dev/sda2`.
    pub device: String,

    /// Mount point inside the target, or `swap`.
    pub mountpoint: String,

    /// Filesystem type (`ext4`, `vfat`, `swap`, ...).
    pub filesystem: String,

    /// Mount options.
    pub options: String,
}

impl MountEntry {
    pub fn new(
        device: impl Into<String>,
        mountpoint: impl Into<String>,
        filesystem: impl Into<String>,
    ) -> Self {
        let mountpoint = mountpoint.into();
        let filesystem = filesystem.into();

        let options = default_options(&filesystem);

        Self {
            device: device.into(),
            mountpoint,
            filesystem,
            options,
        }
    }

    #[allow(dead_code)]
    pub fn with_options(mut self, options: impl Into<String>) -> Self {
        self.options = options.into();

        self
    }

    /// The fstab line, with mount(8)'s dump/pass columns: the root
    /// filesystem is fscked first, other filesystems after it, swap and
    /// the ESP never (the ESP has no fsck at boot).
    pub fn line(&self) -> String {
        let pass = if self.filesystem == "swap" {
            "0"
        } else if self.mountpoint == "/" {
            "1"
        } else if matches!(self.filesystem.as_str(), "vfat" | "exfat") {
            "0"
        } else {
            "2"
        };

        let mountpoint = if self.filesystem == "swap" {
            "none"
        } else {
            &self.mountpoint
        };

        format!(
            "{}\t{}\t{}\t{}\t0\t{}",
            self.device, mountpoint, self.filesystem, self.options, pass
        )
    }
}

fn default_options(filesystem: &str) -> String {
    match filesystem {
        "swap" => "defaults".to_string(),
        // The ESP is FAT: the umask keeps it readable for the firmware
        // loader without making entries world-writable.
        "vfat" => "rw,relatime,fmask=0022,dmask=0022".to_string(),
        _ => "rw,relatime".to_string(),
    }
}

/// Parse `--mount DEVICE:MOUNTPOINT[:FSTYPE]` into a [`MountEntry`].
///
/// `DEVICE` may contain a colon-free form only (`/dev/sda2`, `UUID=...`,
/// `LABEL=...`); the mountpoint and type are always colon-separated.
pub fn parse_mount(specification: &str) -> anyhow::Result<MountEntry> {
    let mut parts = specification.split(':');

    let device = parts
        .next()
        .filter(|device| !device.is_empty())
        .ok_or_else(|| anyhow::anyhow!("--mount '{specification}': device is empty"))?;

    let mountpoint = parts
        .next()
        .filter(|mountpoint| !mountpoint.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("--mount '{specification}': expected DEVICE:MOUNTPOINT[:FSTYPE]")
        })?;

    let filesystem = parts
        .next()
        .unwrap_or(if mountpoint == "/" || mountpoint == "swap" {
            "ext4"
        } else {
            "auto"
        });

    if parts.next().is_some() {
        anyhow::bail!("--mount '{specification}': too many fields");
    }

    if !mountpoint.starts_with('/') && mountpoint != "swap" {
        anyhow::bail!("--mount '{specification}': mountpoint must be absolute");
    }

    Ok(MountEntry::new(device, mountpoint, filesystem))
}

/// What `configure` wrote, for the report and for tests.
#[derive(Debug, Default)]
pub struct Configured {
    /// Root-relative paths that were written.
    pub files: Vec<String>,
}

/// Write the identity files and fstab for `root`.
///
/// `mounts` may be empty when the target is a plain directory rather than
/// a mounted drive; an empty fstab is written then, because an fstab
/// copied from the build host would describe the wrong machine.
pub fn configure(
    root: &Root,
    config: &BootstrapConfig,
    mounts: &[MountEntry],
) -> anyhow::Result<Configured> {
    let mut configured = Configured::default();

    let files: [(&str, String); 6] = [
        (
            "/etc/hostname",
            format!("{}\n", config.system.hostname.trim()),
        ),
        (
            "/etc/locale.conf",
            format!("LANG={}\n", config.system.locale.trim()),
        ),
        (
            "/etc/vconsole.conf",
            format!("KEYMAP={}\n", config.system.keymap.trim()),
        ),
        ("/etc/os-release", os_release(config)),
        (
            "/etc/systemplumber/systemplumber.toml",
            installed_by(config),
        ),
        ("/etc/fstab", fstab(mounts)),
    ];

    for (path, content) in files {
        write(root, path, &content, Some("0644"))?;
        configured.files.push(path.to_string());
    }

    // `/etc/localtime` is a symlink into the zoneinfo database, which is
    // why `system.timezone` is a zone *name* rather than a command.
    let localtime = root.join("/etc/localtime");
    let zone = format!("/usr/share/zoneinfo/{}", config.system.timezone.trim());

    if localtime.symlink_metadata().is_ok() {
        std::fs::remove_file(&localtime)?;
    }

    #[cfg(unix)]
    std::os::unix::fs::symlink(&zone, &localtime)?;

    configured.files.push("/etc/localtime".to_string());

    // The locale has to be enabled before `locale-gen` builds it;
    // running `locale-gen` itself is a `bootstrap.commands` entry,
    // because it needs the target's own glibc.
    enable_locale(root, &config.system.locale)?;

    Ok(configured)
}

/// Turn `#en_US.UTF-8 UTF-8` into `en_US.UTF-8 UTF-8` in
/// `/etc/locale.gen`, leaving every other line alone.
fn enable_locale(root: &Root, locale: &str) -> anyhow::Result<()> {
    let path = root.join("/etc/locale.gen");

    if !path.exists() {
        return Ok(());
    }

    let contents = std::fs::read_to_string(&path)?;
    let locale = locale.trim();

    let wanted = |line: &str| {
        let uncommented = line
            .trim()
            .strip_prefix('#')
            .unwrap_or(line.trim())
            .trim_start();

        uncommented == locale || uncommented.starts_with(&format!("{locale} "))
    };

    let mut found = false;

    let mut updated: Vec<String> = contents
        .lines()
        .map(|line| {
            if wanted(line) {
                found = true;

                line.trim()
                    .strip_prefix('#')
                    .unwrap_or(line.trim())
                    .trim_start()
                    .to_string()
            } else {
                line.to_string()
            }
        })
        .collect();

    if !found {
        // The locale is missing from the template entirely (a minimal
        // glibc ships a short list); appending is what an admin does.
        updated.push(locale.to_string());
    }

    let joined = format!("{}\n", updated.join("\n"));

    if joined != contents {
        std::fs::write(&path, joined)?;
    }

    Ok(())
}

fn fstab(mounts: &[MountEntry]) -> String {
    let mut contents = String::from(
        "# /etc/fstab: static file system information.\n\
         # Generated by SystemPlumber from bootstrap.toml.\n\
         # <device>\t<mount point>\t<type>\t<options>\t<dump>\t<pass>\n",
    );

    for entry in mounts {
        contents.push_str(&entry.line());
        contents.push('\n');
    }

    contents
}

fn os_release(config: &BootstrapConfig) -> String {
    format!(
        "NAME=\"SystemPlumber\"\n\
         ID=systemplumber\n\
         PRETTY_NAME=\"SystemPlumber {}\"\n\
         ARCHITECTURE={}\n",
        config.system.hostname.trim(),
        config.system.architecture.trim()
    )
}

/// The file that makes the target a *SystemPlumber* root: the same
/// settings `flush` used, so later commands know the layout even after
/// the build configuration is deleted.
fn installed_by(config: &BootstrapConfig) -> String {
    format!(
        "# Written by `flush bootstrap`: what this root was built as.\n\
         hostname = \"{}\"\n\
         architecture = \"{}\"\n\
         kernel = \"{}\"\n\
         init = \"{}\"\n\
         initramfs = \"{}\"\n\
         bootloader = \"{}\"\n",
        config.system.hostname.trim(),
        config.system.architecture.trim(),
        config.kernel.package.trim(),
        config.init_sys.provider.trim(),
        config.init_sys.initramfs.trim(),
        config.bootloader.provider.trim()
    )
}

fn write(root: &Root, path: &str, content: &str, mode: Option<&str>) -> anyhow::Result<()> {
    let destination = root.join(path);

    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }

    std::fs::write(&destination, content)?;

    if let Some(mode) = mode {
        set_mode(&destination, mode)?;
    }

    Ok(())
}

fn set_mode(path: &Path, mode: &str) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mode = u32::from_str_radix(mode, 8)?;

        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }

    #[cfg(not(unix))]
    let _ = (path, mode);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root() -> (TempRoot, Root) {
        let temp = TempRoot::new();

        let root = Root::new(temp.path());
        root.create_layout().unwrap();

        (temp, root)
    }

    fn read(root: &Root, path: &str) -> String {
        std::fs::read_to_string(root.join(path)).expect(path)
    }

    #[test]
    fn fstab_marks_the_root_for_fsck_and_the_esp_not() {
        let root_entry = MountEntry::new("LABEL=ARCH", "/", "ext4");
        let esp_entry = MountEntry::new("UUID=1234-ABCD", "/efi", "vfat");
        let swap = MountEntry::new("UUID=dead-beef", "swap", "swap");

        assert_eq!(root_entry.line(), "LABEL=ARCH\t/\text4\trw,relatime\t0\t1");
        assert_eq!(
            esp_entry.line(),
            "UUID=1234-ABCD\t/efi\tvfat\trw,relatime,fmask=0022,dmask=0022\t0\t0"
        );
        assert_eq!(swap.line(), "UUID=dead-beef\tnone\tswap\tdefaults\t0\t0");
    }

    #[test]
    fn configure_writes_identity_files_and_the_mount_table() {
        let (_temp, root) = temp_root();

        let mut config = BootstrapConfig::default();
        config.system.hostname = "plumber".to_string();
        config.system.timezone = "Europe/Berlin".to_string();
        config.system.locale = "tr_TR.UTF-8".to_string();
        config.system.keymap = "tr".to_string();

        let mounts = vec![MountEntry::new("LABEL=ARCH", "/", "ext4")];

        let configured = configure(&root, &config, &mounts).unwrap();

        assert_eq!(read(&root, "/etc/hostname"), "plumber\n");
        assert_eq!(read(&root, "/etc/locale.conf"), "LANG=tr_TR.UTF-8\n");
        assert_eq!(read(&root, "/etc/vconsole.conf"), "KEYMAP=tr\n");
        assert!(read(&root, "/etc/fstab").contains("LABEL=ARCH\t/\text4"));

        assert_eq!(
            std::fs::read_link(root.join("/etc/localtime")).unwrap(),
            std::path::PathBuf::from("/usr/share/zoneinfo/Europe/Berlin")
        );

        assert!(configured.files.contains(&"/etc/fstab".to_string()));
    }

    /// The target is not this host: an empty mount list must not copy
    /// the *build* machine's fstab into it.
    #[test]
    fn without_mounts_fstab_is_empty_but_present() {
        let (_temp, root) = temp_root();

        configure(&root, &BootstrapConfig::default(), &[]).unwrap();

        let fstab = read(&root, "/etc/fstab");

        assert!(fstab.contains("Generated by SystemPlumber"), "{fstab}");
        assert!(!fstab.contains("/dev/sd"), "no host devices: {fstab}");
    }

    #[test]
    fn locale_gen_is_enabled_and_reruns_are_stable() {
        let (_temp, root) = temp_root();

        let locale_gen = root.join("/etc/locale.gen");
        std::fs::write(
            &locale_gen,
            "#en_US.UTF-8 UTF-8\n#tr_TR.UTF-8 UTF-8\nen_GB.UTF-8 UTF-8\n",
        )
        .unwrap();

        let mut config = BootstrapConfig::default();
        config.system.locale = "tr_TR.UTF-8".to_string();

        configure(&root, &config, &[]).unwrap();

        let first = read(&root, "/etc/locale.gen");

        assert!(first.contains("\ntr_TR.UTF-8 UTF-8"), "{first}");
        assert!(
            first.contains("#en_US.UTF-8"),
            "others stay commented: {first}"
        );
        assert!(first.contains("\nen_GB.UTF-8 UTF-8"), "{first}");

        // Re-running must not duplicate or flip anything else.
        configure(&root, &config, &[]).unwrap();

        assert_eq!(read(&root, "/etc/locale.gen"), first);
    }

    #[test]
    fn a_missing_locale_is_appended() {
        let (_temp, root) = temp_root();

        std::fs::write(root.join("/etc/locale.gen"), "#en_US.UTF-8 UTF-8\n").unwrap();

        let mut config = BootstrapConfig::default();
        config.system.locale = "de_DE.UTF-8".to_string();

        configure(&root, &config, &[]).unwrap();

        assert!(
            read(&root, "/etc/locale.gen").contains("de_DE.UTF-8"),
            "{}",
            read(&root, "/etc/locale.gen")
        );
    }

    #[test]
    fn mount_specifications_parse() {
        let root = parse_mount("/dev/sda2:/:ext4").unwrap();
        assert_eq!(root.device, "/dev/sda2");
        assert_eq!(root.filesystem, "ext4");

        let esp = parse_mount("UUID=1234-ABCD:/efi:vfat").unwrap();
        assert_eq!(esp.device, "UUID=1234-ABCD");
        assert_eq!(esp.filesystem, "vfat");

        // The filesystem type is inferred for the root when omitted.
        let inferred = parse_mount("/dev/sda2:/").unwrap();
        assert_eq!(inferred.filesystem, "ext4");

        assert!(parse_mount("nonsense").is_err());
        assert!(parse_mount("/dev/sda2:relative").is_err());
        assert!(parse_mount("/dev/sda2:/:ext4:extra").is_err());
    }

    struct TempRoot(std::path::PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "systemplumber-config-{}-{}",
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

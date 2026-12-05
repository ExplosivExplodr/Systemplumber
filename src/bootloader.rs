//! Boot entries for an installed root.
//!
//! `flush` does not execute package scriptlets, so nothing registers a
//! boot entry for you. Instead of printing instructions, this module
//! writes the files a bootloader reads - what `bootctl install` and
//! `grub-mkconfig` would produce for a single-kernel system - using the
//! kernel that is actually installed.
//!
//! Both layouts are driven by `bootstrap.toml`:
//!
//! * `systemd-boot`: `<esp>/loader/loader.conf` plus
//!   `<esp>/loader/entries/<entry>.conf`.
//! * `grub`: `/boot/grub/grub.cfg` with `search --label/--fs-uuid`.
//!
//! Registering an *NVRAM* entry (`efibootmgr -c`) is firmware state, not
//! a file, so its exact command is printed instead: on removable media
//! it is not needed at all (systemd-boot's removable fallback path), and
//! on a fixed disk it has to run on the machine being installed, not
//! inside a chroot.

use std::path::Path;

use crate::bootstrap::BootstrapConfig;
use crate::root::Root;

/// The installed kernel release, e.g. `6.12.1-arch1-1`, read from
/// `/usr/lib/modules/<release>/vmlinuz`.
pub fn kernel_release(root: &Root) -> Option<String> {
    let mut releases: Vec<String> = std::fs::read_dir(root.join("/usr/lib/modules"))
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().join("vmlinuz").exists())
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .collect();

    releases.sort();

    releases.pop()
}

/// The initramfs name the configured generator produces.
///
/// `mkinitcpio` and `booster` write a fixed name; `dracut` includes the
/// kernel release unless told otherwise.
fn initramfs_file(config: &BootstrapConfig, release: &str) -> String {
    match config.init_sys.initramfs.as_str() {
        "dracut" => format!("/boot/initramfs-{release}.img"),
        _ => "/boot/initramfs-linux.img".to_string(),
    }
}

/// Whether the ESP is mounted at `/boot`, in which case the kernel and
/// initramfs are already on it and a `systemd-boot` entry refers to them
/// directly.
fn esp_is_boot(config: &BootstrapConfig) -> bool {
    config.bootloader.esp.trim_end_matches('/') == "/boot"
}

/// `root=<device> rw <extra options>`, without repeating `rw`.
fn boot_options(config: &BootstrapConfig, root_device: &str) -> String {
    let mut options = vec!["rw".to_string()];

    for option in config.bootloader.kernel_options.split_whitespace() {
        if !options.iter().any(|existing| existing == option) {
            options.push(option.to_string());
        }
    }

    format!("root={root_device} {}", options.join(" "))
}

/// What was written, and what still needs a human.
#[derive(Debug, Default)]
pub struct BootEntries {
    pub files: Vec<String>,

    /// Commands that need firmware access or the running system.
    pub manual: Vec<String>,
}

/// Write the boot entries for the kernel now installed in `root`, and
/// return the one command that has to run on the machine itself.
pub fn write(
    root: &Root,
    config: &BootstrapConfig,
    root_device: &str,
) -> anyhow::Result<BootEntries> {
    let mut written = BootEntries::default();

    let release = kernel_release(root).ok_or_else(|| {
        anyhow::anyhow!(
            "no kernel found under /usr/lib/modules; install {} before writing boot entries",
            config.kernel.package
        )
    })?;

    match config.bootloader.provider.as_str() {
        "systemd-boot" => write_systemd_boot(root, config, root_device, &release, &mut written)?,
        "grub" => write_grub(root, config, root_device, &release, &mut written)?,
        other => anyhow::bail!("unsupported bootloader provider '{other}'"),
    }

    // The initramfs generator needs its preset before it can run.
    write_mkinitcpio_preset(root, config, &release, &mut written)?;

    written.manual.push(format!(
        "efibootmgr --create --disk /dev/<esp-disk> --part <esp-partition> \
         --label '{}' --loader '{}'",
        config.system.hostname,
        if config.bootloader.provider == "grub" {
            "\\EFI\\GRUB\\grubx64.efi"
        } else {
            "\\EFI\\systemd\\systemd-bootx64.efi"
        }
    ));

    Ok(written)
}

fn write_systemd_boot(
    root: &Root,
    config: &BootstrapConfig,
    root_device: &str,
    release: &str,
    written: &mut BootEntries,
) -> anyhow::Result<()> {
    let esp = config.bootloader.esp.trim_end_matches('/');
    let entry = config.boot_entry();

    let loader_conf = format!(
        "# Written by SystemPlumber.\n\
         default {entry}.conf\n\
         timeout 4\n\
         console-mode max\n"
    );

    // On the ESP itself the kernel lives at its Arch location (`/vmlinuz-linux`)
    // when the ESP is `/boot`; otherwise systemd-boot cannot see the
    // root filesystem, and `$boot` (the ESP) is the only place a kernel
    // can come from - so a separate ESP needs the kernel copied there,
    // which `flush image` does.
    let kernel = if esp_is_boot(config) {
        "/vmlinuz-linux".to_string()
    } else {
        format!("/{release}/vmlinuz-linux")
    };

    let initrd = if esp_is_boot(config) {
        "/initramfs-linux.img".to_string()
    } else {
        format!("/{release}/initramfs-linux.img")
    };

    let entry_conf = format!(
        "title   {title}\n\
         linux   {kernel}\n\
         initrd  {initrd}\n\
         options {options}\n",
        title = if config.kernel.package == "linux" {
            "Arch Linux".to_string()
        } else {
            format!("Arch Linux ({})", config.kernel.package)
        },
        options = boot_options(config, root_device),
    );

    write_file(root, &format!("{esp}/loader/loader.conf"), &loader_conf)?;
    written.files.push(format!("{esp}/loader/loader.conf"));

    write_file(
        root,
        &format!("{esp}/loader/entries/{entry}.conf"),
        &entry_conf,
    )?;
    written
        .files
        .push(format!("{esp}/loader/entries/{entry}.conf"));

    Ok(())
}

fn write_grub(
    root: &Root,
    config: &BootstrapConfig,
    root_device: &str,
    release: &str,
    written: &mut BootEntries,
) -> anyhow::Result<()> {
    // grub reads the root filesystem, so kernel and initramfs are
    // addressed by their location inside it.
    let initramfs = initramfs_file(config, release);
    let initramfs = format!("/boot/{}", initramfs.trim_start_matches("/boot/"));

    let search = if let Some(label) = root_device.strip_prefix("LABEL=") {
        format!("search --no-floppy --label {label} --set=root")
    } else if let Some(uuid) = root_device.strip_prefix("UUID=") {
        format!("search --no-floppy --fs-uuid {uuid} --set=root")
    } else {
        format!("set root=({root_device})")
    };

    let grub_cfg = format!(
        "# Written by SystemPlumber.\n\
         set default=0\n\
         set timeout=4\n\
         \n\
         menuentry \"Arch Linux\" {{\n\
         \t{search}\n\
         \tlinux /boot/vmlinuz-linux {options}\n\
         \tinitrd {initramfs}\n\
         }}\n",
        options = boot_options(config, root_device),
    );

    write_file(root, "/boot/grub/grub.cfg", &grub_cfg)?;
    written.files.push("/boot/grub/grub.cfg".to_string());

    Ok(())
}

/// Write the `mkinitcpio` preset for the configured kernel.
///
/// The `linux` package ships no preset: `/etc/mkinitcpio.d/*.preset` is
/// created by its `.INSTALL` scriptlet, which `flush` cannot run. Without
/// one, `mkinitcpio -P` fails with "No presets found", so the initramfs -
/// and therefore the boot - cannot happen.
///
/// Writing it from the configuration is the same trade the rest of this
/// module makes: the file is derived from `bootstrap.toml`, so no
/// scriptlet is needed for a single-kernel system.
fn write_mkinitcpio_preset(
    root: &Root,
    config: &BootstrapConfig,
    release: &str,
    written: &mut BootEntries,
) -> anyhow::Result<()> {
    if config.init_sys.initramfs != "mkinitcpio" {
        return Ok(());
    }

    // `autodetect` inspects the *running* machine, which in a build
    // chroot is the host: it pulls in the host's filesystem modules and
    // then fails on modules the target kernel does not ship
    // ("module not found: ocfs2_dlmfs"). A bootstrapped system needs a
    // deterministic set, not the builder's hardware.
    //
    // This is also why the config is written here rather than left to
    // the package: `mkinitcpio`'s stock file is tuned for a running
    // system, and `flush` knows the target is different.
    // The hook set is deliberately minimal.
    //
    // `autodetect`, `kms` and `fsck` all inspect the machine the build
    // runs on - in a chroot that is the builder, not the target. Worse,
    // `filesystems` calls `add_checked_modules` over the whole kernel
    // tree, which in a chroot reports every module it cannot resolve
    // ("module not found: ocfs2_dlmfs") and makes `mkinitcpio -P` exit
    // non-zero.
    //
    // The filesystem modules an ext4 root needs are named explicitly, so
    // the image is built from a list rather than by enumerating the
    // kernel tree - the same trade the rest of `flush` makes. The
    // `filesystems` hook is unnecessary once the modules are named, and
    // `fsck` (which enumerates) can be re-added on the real system.
    let mkinitcpio_conf = mkinitcpio_conf_content(false);

    // A file named in `[[bootstrap.files]]` is the user's decision and
    // wins: it is written before the packages are installed precisely so
    // the target can carry a different hook set (a live medium's, for
    // one). Write *that* content rather than the installed system's.
    let declared = config
        .bootstrap
        .files
        .iter()
        .find(|file| file.path == "/etc/mkinitcpio.conf");

    match declared {
        Some(file) => {
            write_file(root, "/etc/mkinitcpio.conf", &file.content)?;
            written
                .files
                .push("/etc/mkinitcpio.conf (from bootstrap.files)".to_string());
        }
        None => {
            write_file(root, "/etc/mkinitcpio.conf", &mkinitcpio_conf)?;
            written.files.push("/etc/mkinitcpio.conf".to_string());
        }
    }

    // `arch` for the default kernel, matching the boot entry name.
    let name = if config.kernel.package == "linux" {
        "linux".to_string()
    } else {
        config.kernel.package.trim_start_matches("linux-").to_string()
    };

    let preset = format!(
        "# Written by SystemPlumber.\n\
         # The `{}` package creates this with a scriptlet; flush writes it\n\
         # from bootstrap.toml instead.\n\
         ALL_config=\"/etc/mkinitcpio.conf\"\n\
         ALL_kver=\"/boot/vmlinuz-{name}\"\n\
         \n\
         PRESETS=('default')\n\
         \n\
         default_image=\"/boot/initramfs-{name}.img\"\n",
        config.kernel.package,
    );

    let path = format!("/etc/mkinitcpio.d/{name}.preset");

    write_file(root, &path, &preset)?;
    written.files.push(path);

    // `modules.dep` is created by `kmod`'s post_install scriptlet, which
    // `flush` cannot run. Without it nothing can resolve a module by
    // name: `mkinitcpio` reports "module not found" for every module it
    // is asked for, including `vfat`, and exits non-zero.
    //
    // Running `depmod` here is the managed equivalent of that scriptlet.
    // It needs the target's own binaries, so it does not belong in this
    // module (which writes files, not runs commands) - but the
    // *consequence* is worth stating where the preset is written, since
    // that is the file it affects.

    // `mkinitcpio -P` also needs the kernel image at the path the preset
    // names; the kernel package ships it only as `vmlinuz` in the module
    // directory.
    let source = root.join(&format!("/usr/lib/modules/{release}/vmlinuz"));
    let destination = root.join(&format!("/boot/vmlinuz-{name}"));

    if source.is_file() && !destination.exists() {
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }

        std::fs::copy(&source, &destination)?;

        written.files.push(format!("/boot/vmlinuz-{name}"));
    }

    // The live image's hook and preset. Written here, not left to
    // `flush image`: they have to exist before `mkinitcpio -P` runs,
    // because that is what generates the live initramfs. Without this
    // step `flush image --format live` finds no hook, and the image it
    // would have to fall back on boots the installed system's `root=`
    // instead of the squashfs.
    crate::live_hook::install(root, crate::image::LIVE_SQUASHFS)?;

    written
        .files
        .push(format!("/etc/mkinitcpio.d/{}.preset", crate::live_hook::preset_name()));

    Ok(())
}

/// The `mkinitcpio.conf` a bootstrapped system gets.
///
/// `live` selects the SystemPlumber live-image variant: **systemd** hooks
/// plus the `sysplumber-live` hook, instead of the udev hook set. That is
/// what replaced the hand-written `/init` whose failures on real hardware
/// (missing applets, literal globs, absent device nodes) were invisible
/// until the kernel panicked.
///
/// The hook it names is installed by [`crate::live_hook::install`], and
/// `build_live` refuses an initramfs that does not actually contain it -
/// a hook missing from `HOOKS=()` is otherwise ignored without a word.
///
/// In both variants `autodetect`, `kms` and `fsck` are absent: they read
/// the *building* machine's hardware, which is not the target's, and
/// `fsck`'s module enumeration fails in a chroot.
pub fn mkinitcpio_conf_content(live: bool) -> String {
    if live {
        return "# Written by SystemPlumber for a live medium.\n\
                #\n\
                # `systemd` rather than `udev`: the live boot is driven by systemd\n\
                # units and by the sysplumber-live hook, which logs every step and\n\
                # stops with a named message instead of a panic.\n\
                #\n\
                # `autodetect`, `kms` and `fsck` are absent for the same reason as\n\
                # on an installed system: they read the building machine.\n\
                MODULES=(isofs squashfs overlay loop)\n\
                BINARIES=()\n\
                FILES=()\n\
                HOOKS=(base systemd modconf block sysplumber-live)\n\
                COMPRESSION=\"zstd\"\n"
            .to_string();
    }

    "# Written by SystemPlumber for a bootstrapped system.\n\
     #\n\
     # Differences from the stock file:\n\
     #\n\
     #   autodetect  - reads the *building* machine's hardware, which is\n\
     #                 rejected here. Use `kms` and `autodetect` after\n\
     #                 installing, when the hardware is known.\n\
     #   kms         - same.\n\
     #   fsck        - enumerates every filesystem in the kernel tree.\n\
     #   filesystems - replaced by the MODULES list below.\n\
     #\n\
     # Add them back on the installed system: `mkinitcpio -P`\n\
     # regenerates the image.\n\
     MODULES=(ext4 vfat)\n\
     BINARIES=()\n\
     FILES=()\n\
     HOOKS=(base udev modconf keyboard keymap consolefont block)\n\
     COMPRESSION=\"zstd\"\n"
        .to_string()
}

fn write_file(root: &Root, path: &str, content: &str) -> anyhow::Result<()> {
    let destination = root.join(path);

    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }

    std::fs::write(&destination, content)?;

    set_mode(&destination, 0o644)?;

    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }

    #[cfg(not(unix))]
    let _ = (path, mode);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A root that looks like it has a kernel installed.
    fn root_with_kernel(release: &str) -> (tempdir::TempDir, Root) {
        let directory = tempdir::TempDir::new("systemplumber-bootloader").unwrap();
        let root = Root::new(directory.path());

        let modules = root.join("/usr/lib/modules").join(release);
        std::fs::create_dir_all(&modules).unwrap();
        std::fs::write(modules.join("vmlinuz"), b"kernel").unwrap();

        (directory, root)
    }

    fn read(root: &Root, path: &str) -> String {
        std::fs::read_to_string(root.join(path)).expect(path)
    }

    /// Regression: the hook set from `[[bootstrap.files]]` used to be
    /// overwritten by the installed system's one, so a live image was
    /// built from `HOOKS=(base udev ...)` and never ran
    /// `sysplumber-live` at all.
    #[test]
    fn a_declared_mkinitcpio_conf_is_not_overwritten() {
        let (_directory, root) = root_with_kernel("6.12.1-arch1-1");

        let mut config = BootstrapConfig::default();

        config.bootstrap.files.push(crate::bootstrap::FileSpec {
            path: "/etc/mkinitcpio.conf".to_string(),
            content: "HOOKS=(base systemd modconf block sysplumber-live)\n".to_string(),
            mode: None,
        });

        std::fs::create_dir_all(root.join("/etc")).unwrap();
        std::fs::write(
            root.join("/etc/mkinitcpio.conf"),
            "HOOKS=(base systemd modconf block sysplumber-live)\n",
        )
        .unwrap();

        write(&root, &config, "/dev/sda2").unwrap();

        let conf = read(&root, "/etc/mkinitcpio.conf");

        assert!(
            conf.contains("sysplumber-live"),
            "the declared hook set must survive: {conf}"
        );
        assert!(!conf.contains("base udev"), "{conf}");
    }

    /// Without a declared file, the installed system's hook set is
    /// written as before.
    #[test]
    fn the_default_mkinitcpio_conf_is_still_written() {
        let (_directory, root) = root_with_kernel("6.12.1-arch1-1");

        let config = BootstrapConfig::default();

        write(&root, &config, "/dev/sda2").unwrap();

        let conf = read(&root, "/etc/mkinitcpio.conf");

        assert!(conf.contains("base udev"), "{conf}");
        assert!(!conf.contains("sysplumber-live"), "{conf}");
    }

    #[test]
    fn kernel_release_is_read_from_the_root() {
        let (_keep, root) = root_with_kernel("6.12.1-arch1-1");

        assert_eq!(kernel_release(&root).as_deref(), Some("6.12.1-arch1-1"));
    }

    #[test]
    fn dracut_initramfs_names_include_the_release() {
        let mut config = BootstrapConfig::default();
        config.init_sys.initramfs = "dracut".to_string();

        assert_eq!(
            initramfs_file(&config, "6.12.1"),
            "/boot/initramfs-6.12.1.img"
        );
    }

    #[test]
    fn rw_is_not_repeated_in_boot_options() {
        let mut config = BootstrapConfig::default();
        config.bootloader.kernel_options = "rw quiet splash".to_string();

        assert_eq!(
            boot_options(&config, "LABEL=ARCH"),
            "root=LABEL=ARCH rw quiet splash"
        );
    }

    /// The default ESP (`/efi`) is not `/boot`, so systemd-boot finds the
    /// kernel under the release directory it was copied into.
    #[test]
    fn systemd_boot_entries_reference_the_installed_kernel() {
        let (_keep, root) = root_with_kernel("6.12.1-arch1-1");

        let config = BootstrapConfig::default();

        let written = write(&root, &config, "LABEL=ARCH").unwrap();

        let loader = read(&root, "/efi/loader/loader.conf");
        assert!(loader.contains("default arch.conf"), "{loader}");

        let entry = read(&root, "/efi/loader/entries/arch.conf");
        assert!(
            entry.contains("linux   /6.12.1-arch1-1/vmlinuz-linux"),
            "{entry}"
        );
        assert!(
            entry.contains("initrd  /6.12.1-arch1-1/initramfs-linux.img"),
            "{entry}"
        );
        assert!(entry.contains("root=LABEL=ARCH rw quiet"), "{entry}");

        // The loader files plus the initramfs inputs, checked by name so
        // adding a file does not require rewriting the test.
        for expected in [
            "/efi/loader/loader.conf",
            "/efi/loader/entries/arch.conf",
            "/etc/mkinitcpio.conf",
            "/etc/mkinitcpio.d/linux.preset",
            "/boot/vmlinuz-linux",
        ] {
            assert!(
                written.files.contains(&expected.to_string()),
                "missing {expected} in {:?}",
                written.files
            );
        }

        assert_eq!(written.manual.len(), 1);
        assert!(written.manual[0].contains("efibootmgr --create"));
    }

    /// The `linux` package creates its preset with a scriptlet `flush`
    /// cannot run, so `mkinitcpio -P` would fail with "No presets found"
    /// - which is exactly what broke the first live build.
    #[test]
    fn an_initramfs_preset_is_written_for_mkinitcpio() {
        let (_keep, root) = root_with_kernel("6.12.1-arch1-1");

        write(&root, &BootstrapConfig::default(), "LABEL=ARCH").unwrap();

        let preset = read(&root, "/etc/mkinitcpio.d/linux.preset");

        assert!(preset.contains("ALL_kver=\"/boot/vmlinuz-linux\""), "{preset}");
        assert!(preset.contains("PRESETS=('default')"), "{preset}");
        assert!(
            preset.contains("default_image=\"/boot/initramfs-linux.img\""),
            "{preset}"
        );

        // The kernel must be where the preset says it is.
        assert!(root.join("/boot/vmlinuz-linux").is_file());
    }

    /// A different generator has no presets to write.
    #[test]
    fn no_preset_is_written_for_another_generator() {
        let (_keep, root) = root_with_kernel("6.12.1-arch1-1");

        let mut config = BootstrapConfig::default();
        config.init_sys.initramfs = "dracut".to_string();

        write(&root, &config, "LABEL=ARCH").unwrap();

        assert!(!root.join("/etc/mkinitcpio.d/linux.preset").exists());
    }

    /// With the ESP at `/boot` the kernel is already where systemd-boot
    /// looks for it.
    #[test]
    fn esp_at_boot_uses_archs_flat_layout() {
        let (_keep, root) = root_with_kernel("6.12.1-arch1-1");

        let mut config = BootstrapConfig::default();
        config.bootloader.esp = "/boot".to_string();

        write(&root, &config, "LABEL=ARCH").unwrap();

        let entry = read(&root, "/boot/loader/entries/arch.conf");
        assert!(entry.contains("linux   /vmlinuz-linux"), "{entry}");
        assert!(entry.contains("initrd  /initramfs-linux.img"), "{entry}");
    }

    /// grub reads the root filesystem, so its config points into it.
    #[test]
    fn grub_config_searches_for_the_root_label() {
        let (_keep, root) = root_with_kernel("6.12.1-arch1-1");

        let mut config = BootstrapConfig::default();
        config.bootloader.provider = "grub".to_string();

        write(&root, &config, "LABEL=ARCH").unwrap();

        let grub = read(&root, "/boot/grub/grub.cfg");
        assert!(
            grub.contains("search --no-floppy --label ARCH --set=root"),
            "{grub}"
        );
        assert!(grub.contains("linux /boot/vmlinuz-linux"), "{grub}");
        assert!(grub.contains("initrd /boot/initramfs-linux.img"), "{grub}");
    }

    #[test]
    fn a_root_without_a_kernel_is_reported() {
        let directory = tempdir::TempDir::new("systemplumber-bootloader").unwrap();
        let root = Root::new(directory.path());

        let error = write(&root, &BootstrapConfig::default(), "LABEL=ARCH")
            .unwrap_err()
            .to_string();

        assert!(error.contains("no kernel found"), "{error}");
    }

    /// The temp root helper needs a dev-dependency; keep the module
    /// self-contained instead by implementing the little we use.
    mod tempdir {
        pub struct TempDir(std::path::PathBuf);

        impl TempDir {
            pub fn new(prefix: &str) -> std::io::Result<Self> {
                let base = std::env::temp_dir();

                let unique = format!(
                    "{prefix}-{}-{}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos()
                );

                let path = base.join(unique);
                std::fs::create_dir_all(&path)?;

                Ok(Self(path))
            }

            pub fn path(&self) -> &std::path::Path {
                &self.0
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }
}

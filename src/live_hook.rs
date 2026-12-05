//! The `sysplumber-live` mkinitcpio hook.
//!
//! The live image once booted a hand-written `/init` that mounted the
//! media, the squashfs and an overlay itself. That was replaced by a
//! `run_hook` script, and now by **systemd units**, which is where this
//! ends: `mkinitcpio` builds a real systemd initramfs, and the boot is
//! driven by unit files rather than by script we maintain.
//!
//! Why units beat a hook script here:
//!
//! * `systemd-fstab-generator` already builds a `sysroot.mount` from
//!   `root=`; a live medium has no such device, so the unit written here
//!   *replaces* it. That is the mechanism systemd provides for exactly
//!   this, and it needs no `mount` calls of our own.
//! * ordering, `Requires=` and failure handling are declared
//!   (`After=systemd-udev-settle.service`, `OnFailure=emergency.target`)
//!   instead of encoded in `if` statements;
//! * the unit output is visible in `systemctl status`, and a failure
//!   names the unit that failed;
//! * binaries come from the units' own `Exec*` lines, resolved by
//!   mkinitcpio's systemd hook, so there is no hand-kept applet or
//!   binary list.
//!
//! The only shell left is the device search in
//! `sysplumber-media.service`, because finding "whichever device carries
//! the squashfs" is not something a unit can express.

use crate::root::Root;

/// Where the hook files live inside a target root.
const INSTALL_HOOK: &str = "/usr/lib/initcpio/install/sysplumber-live";

/// The hook name, as written in `HOOKS=()`.
pub const HOOK_NAME: &str = "sysplumber-live";

/// `mkinitcpio` looks in `/etc/mkinitcpio.d/` for presets.
const PRESET_DIR: &str = "/etc/mkinitcpio.d";

/// The preset the live image is generated from.
///
/// A *separate* preset rather than the `linux` one is deliberate: the
/// target's own `/boot/initramfs-linux.img` must keep the target's hook
/// set, or it would spend every boot looking for an installation medium
/// that is not there.
const LIVE_PRESET: &str = "sysplumber-live";

/// The `mkinitcpio` image this module generates, relative to the root.
pub const LIVE_INITRAMFS: &str = "/boot/initramfs-sysplumber-live.img";

/// Install the hook, the units it puts in the image, and the preset that
/// builds the live initramfs from them.
///
/// Returns the name of the preset (`mkinitcpio <name>` generates its
/// image). The caller must run that, *after* `/etc/mkinitcpio.conf`
/// names the hook - `mkinitcpio` ignores a hook that is not in `HOOKS=()`,
/// and the initramfs then boots looking for a `root=` device.
pub fn install(root: &Root, squashfs_path: &str) -> anyhow::Result<String> {
    write(root, INSTALL_HOOK, &install_script(squashfs_path))?;
    write(root, FIND_MEDIA_SCRIPT, &find_media_script(squashfs_path))?;

    for (path, content) in units(squashfs_path) {
        write_file(root, path, &content, 0o644)?;
    }

    write(root, &format!("{PRESET_DIR}/{LIVE_PRESET}.preset"), &preset_script(root))?;

    Ok(LIVE_PRESET.to_string())
}

/// Returns the argument to give `mkinitcpio` to build the live image.
pub fn preset_name() -> &'static str {
    LIVE_PRESET
}

/// The preset file. The kernel path is read from the target's own
/// `/linux.preset` when there is one, so a system with a kernel named
/// anything but `linux` still gets the right `vmlinuz`.
fn preset_script(root: &Root) -> String {
    format!(
        "# Written by SystemPlumber. Builds the live medium's initramfs.\n\
         #\n\
         # Separate from the target's own preset on purpose: this image\n\
         # finds the installation medium and stacks the squashfs overlay\n\
         # before switching to the real init.\n\
         #\n\
         #   flush -r <root> --chroot 'mkinitcpio -P'\n\
         #\n\
         # generates it, and `flush image --format live` copies the result.\n\
         ALL_config=\"/etc/mkinitcpio.conf\"\n\
         ALL_kver=\"{kver}\"\n\
         \n\
         PRESETS=('default')\n\
         \n\
         default_image=\"{image}\"\n",
        kver = kernel_version(root),
        image = LIVE_INITRAMFS,
    )
}

/// `/boot/vmlinuz-<release>`, the path `flush bootstrap` writes.
///
/// The kernel's name is not always `linux`: `flush bootstrap` names its
/// preset after `kernel.package` (`linux-lts`, `linux-zen`, ...), so the
/// non-live presets are searched rather than assuming one filename. The
/// live preset is skipped - it is the file being written.
fn kernel_version(root: &Root) -> String {
    if let Ok(entries) = std::fs::read_dir(root.join("/etc/mkinitcpio.d")) {
        let mut presets: Vec<_> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().is_some_and(|extension| extension == "preset")
                    && path.file_stem().is_some_and(|stem| stem != LIVE_PRESET)
            })
            .collect();

        presets.sort();

        for preset in presets {
            if let Some(value) = kernel_version_from(&preset) {
                return value;
            }
        }
    }

    let release = crate::bootloader::kernel_release(root).unwrap_or_else(|| "linux".to_string());

    format!("/boot/vmlinuz-{release}")
}

/// `ALL_kver=` from one preset file, if it is set to something usable.
fn kernel_version_from(preset: &std::path::Path) -> Option<String> {
    let contents = std::fs::read_to_string(preset).ok()?;

    contents.lines().find_map(|line| {
        let value = line.trim().strip_prefix("ALL_kver=")?.trim().trim_matches('"');

        if value.is_empty() {
            None
        } else {
            Some(value.to_string())
        }
    })
}

fn write(root: &Root, path: &str, content: &str) -> anyhow::Result<()> {
    write_file(root, path, content, 0o755)
}

/// Same, with an explicit mode: unit files must not be executable.
fn write_file(root: &Root, path: &str, content: &str, mode: u32) -> anyhow::Result<()> {
    let destination = root.join(path);

    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }

    std::fs::write(&destination, content)?;
    set_mode(&destination, mode)?;

    Ok(())
}

fn set_mode(path: &std::path::Path, mode: u32) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }

    #[cfg(not(unix))]
    let _ = (path, mode);

    Ok(())
}

/// The media search, as a real script in the image.
///
/// It lives in a file rather than in an `ExecStart=` line because a
/// multi-line `sh -c '...'` in a unit file is fragile: backslash
/// line-continuation is systemd syntax, not shell's, and a `#` comment
/// inside the quoted program silently comments out the rest of it. That
/// combination produced an `ExecStart` that did not even parse - which
/// no unit-file check catches, because the unit is valid and the *shell*
/// fails at boot.
///
/// The script answers one question: which device carries the squashfs?
/// `/proc/partitions` is the source: devtmpfs does not reliably create
/// block nodes, and an unmatched glob in shell stays literal, so both
/// were silent no-ops before.
/// The media search, as a real script in the image.
///
/// It lives in a file rather than in an `ExecStart=` line because a
/// multi-line `sh -c '...'` in a unit file is fragile: backslash
/// line-continuation is systemd syntax, not shell's, and a `#` comment
/// inside the quoted program silently comments out the rest of it. That
/// combination produced an `ExecStart` that did not even parse - which
/// no unit-file check catches, because the unit is valid and the *shell*
/// fails at boot.
///
/// The script polls rather than relying on ordering. `After=` between two
/// oneshot units in the initramfs is not enough: udev is still processing
/// coldplug events when systemd starts this service, so a single pass
/// found an empty `/proc/partitions` and gave up in under a second. A
/// device that is not there *yet* is not a device that is absent, and the
/// script is the only thing that can tell the difference.
pub(crate) fn find_media_script(squashfs_path: &str) -> String {
    format!(
        r#"#!/bin/sh
# Written by SystemPlumber. Mount the live medium and print its device.
#
# Exits non-zero, with the device list and the reason on stderr, when no
# device carries the squashfs - the unit then fails into emergency.target
# with that message, instead of the boot dying silently.

# Absolute paths: a systemd unit's PATH is a minimal default, and this
# script runs before anything has set up the environment.
MOUNT=/usr/bin/mount
UMOUNT=/usr/bin/umount
MKDIR=/usr/bin/mkdir
CAT=/usr/bin/cat
SLEEP=/usr/bin/sleep

MEDIA=/run/sysplumber/media
SQUASHFS_RO=/run/sysplumber/ro
SQUASHFS_IMAGE={squashfs_path}

# Where the ISO9660 volume begins, in bytes.
#
# `flush image` passes `-partition_offset 16` to xorriso (see
# `uefi_iso_arguments` in src/image.rs), which moves the volume to sector
# 16 so the appended ESP's GPT is valid. The consequence is that the
# filesystem no longer starts at the beginning of the device: mounting
# the bare device, or its first partition, fails with "wrong fs type".
ISO_OFFSET={iso_offset}

# How long to wait for the medium to appear, in seconds. A CD/DVD drive
# can take several seconds to spin up, and a USB stick enumerates after
# the root hub - both are normal, and both used to look like "no media".
TIMEOUT=30

"$MKDIR" -p "$MEDIA" "$SQUASHFS_RO" || exit 1

# Try every block device once. Prints the device and returns 0 on
# success; returns 1 if nothing carried the squashfs.
#
# The image is built with `-partition_offset 16`, so the ISO9660
# filesystem starts 16 sectors in and the *whole disk* cannot be mounted
# as iso9660 - only the partition that starts there. Partitions are
# therefore tried first, then whole disks (which is what a stick written
# without a partition table needs).
#
# `/proc/partitions` is the kernel's own list: devtmpfs does not reliably
# create block nodes, and an unmatched glob stays literal, so both of
# those were silent no-ops in earlier versions.
try_once() {{
    partitions=""
    disks=""

    while read -r major minor blocks name; do
        case "$name" in
            major|Name|name|'') continue ;;
        esac
        case "$major$minor" in
            *[!0-9]*) continue ;;
        esac

        # A device with a "partition" attribute is a partition of another.
        if [ -e "/sys/class/block/$name/partition" ]; then
            partitions="$partitions $name"
        else
            disks="$disks $name"
        fi
    done < /proc/partitions

    for name in $partitions $disks; do
        device=/dev/$name

        [ -b "$device" ] || continue

        if ! "$MOUNT" -t iso9660 -o ro "$device" "$MEDIA" 2>/dev/null; then
            # `-partition_offset 16` puts the ISO9660 volume at sector 16
            # of the *whole device*, so neither the bare device nor the
            # first partition starts at the filesystem: mounting either
            # fails with "wrong fs type". The volume is reached by
            # seeking to byte 16 * 2048 through a loop device, which is
            # exactly what `-o offset=` does.
            "$MOUNT" -t iso9660 -o "ro,loop,offset=$ISO_OFFSET" \
                "$device" "$MEDIA" 2>/dev/null || continue
        fi

        if [ -e "$MEDIA/$SQUASHFS_IMAGE" ]; then
            echo "$device"
            return 0
        fi

        "$UMOUNT" "$MEDIA" 2>/dev/null
    done

    return 1
}}

elapsed=0

while [ "$elapsed" -lt "$TIMEOUT" ]; do
    if device=$(try_once); then
        exit 0
    fi

    # Every 5 seconds, say what was seen - enough to diagnose a boot from
    # a photograph of the screen, without flooding it.
    if [ $((elapsed % 5)) -eq 0 ]; then
        echo "find-media: waiting for the medium (${{elapsed}}s); devices:" >&2
        "$CAT" /proc/partitions >&2
    fi

    "$SLEEP" 1
    elapsed=$((elapsed + 1))
done

echo "sysplumber: no device carries $SQUASHFS_IMAGE after ${{TIMEOUT}}s" >&2
"$CAT" /proc/partitions >&2
exit 1
"#,
        squashfs_path = squashfs_path,
        iso_offset = crate::image::ISO_PARTITION_OFFSET_BYTES,
    )
}

/// Where the media search script is installed, relative to the root.
pub const FIND_MEDIA_SCRIPT: &str = "/usr/lib/systemplumber/find-media";

/// The systemd units that make up the live boot.
///
/// The overlay root is set up **by systemd**, not by a script of ours.
/// `systemd-fstab-generator` builds `sysroot.mount` from `root=` on the
/// kernel command line; a live medium has no such device, so the unit
/// written here *replaces* it. `/etc/systemd/system` comes earlier in
/// systemd's unit search path than `/run/systemd/generator`, so a unit
/// file there wins over the generated one.
///
/// The chain, all in `initrd-root-fs.target`'s dependency graph:
///
/// 1. `sysplumber-media.service` - wait for the medium, mount its
///    ISO9660 filesystem, then mount `rootfs.squashfs` read-only under
///    it and hand it to the overlay.
/// 2. `sysplumber-rw.mount` - the tmpfs that holds the writable layer,
///    so writes are discarded on reboot.
/// 3. `sysroot.mount` - an overlay of the two, which is what
///    `initrd-switch-root.service` switches into.
///
/// Each unit is `Type=oneshot` with `RemainAfterExit=yes`, the filesystem
/// mounts are ordered `After=systemd-udev-settle.service` (the device is
/// not there until udev has run), and every failure ends at
/// `emergency.target` through systemd itself rather than at a silent
/// PID-1 death.
///
/// Returns `(relative path in the root, contents)` pairs.
pub fn units(squashfs_path: &str) -> Vec<(&'static str, String)> {
    let media = format!(
        r#"# Written by SystemPlumber. Finds the live medium and exposes the
# squashfs that carries the root filesystem.
#
# The search itself is a script (find-media, next to this unit's
# /usr/lib); a unit cannot express "whichever device carries this
# file". Ordering and failure handling stay declarative here.

[Unit]
Description=SystemPlumber live medium
DefaultDependencies=no
# The device nodes appear only after udev has processed the kernel's
# coldplug events. `systemd-udev-settle.service` would say exactly that,
# but it is *not* part of the initramfs, so `After=` on it was silently
# ignored: the search ran before /dev had any device, found nothing in
# /proc/partitions, and failed in well under a second.
#
# `systemd-udev-trigger.service` is the unit that actually exists here
# and is the one that finishes populating /dev.
After=systemd-udev-trigger.service systemd-udevd.service
Wants=systemd-udev-trigger.service
Before=sysroot.mount
OnFailure=emergency.target
OnFailureJobMode=replace-irreversibly

[Service]
Type=oneshot
RemainAfterExit=yes
# Send the search's diagnostics to the console as well as the journal.
# Without this an escalation to emergency mode shows only "Failed to
# start SystemPlumber live medium" and nothing about *why* - which is
# what made this unit hard to debug at all.
StandardOutput=journal+console
StandardError=journal+console
# Prints the device it mounted, so the log says where the root came from.
ExecStart={script}
# The medium stays mounted: the squashfs is read through it.
ExecStart=/usr/bin/mount -t squashfs -o ro /run/sysplumber/media/{squashfs} /run/sysplumber/ro

[Install]
WantedBy=initrd-root-fs.target
"#,
        script = FIND_MEDIA_SCRIPT,
        squashfs = squashfs_path
    );

    let rw = r#"# Written by SystemPlumber. The writable layer of the live root.
#
# A tmpfs, so the live system is writable and forgets everything on
# reboot. `upperdir` and `workdir` must live in the same filesystem as
# each other and as the overlay's upper layer, which is why this is a
# unit of its own instead of a directory in the overlay unit.

[Unit]
Description=SystemPlumber live write layer
DefaultDependencies=no
Before=sysroot.mount
After=sysplumber-media.service
OnFailure=emergency.target
OnFailureJobMode=replace-irreversibly

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/bin/mkdir -p /run/sysplumber/rw
ExecStart=/usr/bin/mount -t tmpfs -o mode=0755 tmpfs /run/sysplumber/rw
ExecStart=/usr/bin/mkdir -p /run/sysplumber/rw/upper /run/sysplumber/rw/work

[Install]
WantedBy=initrd-root-fs.target
"#
    .to_string();

    let sysroot = r#"# Written by SystemPlumber. The live root itself.
#
# This replaces the `sysroot.mount` that systemd-fstab-generator builds
# from `root=` on the kernel command line: `/etc/systemd/system` is
# earlier in the unit search path than `/run/systemd/generator`, so this
# file wins. A live medium has no root partition to mount, so the
# generated unit would fail with "device not found".
#
# The overlay of the read-only squashfs and the tmpfs write layer is what
# initrd-switch-root.service switches into.

[Unit]
Description=SystemPlumber live root
DefaultDependencies=no
After=sysplumber-media.service sysplumber-rw.service
Requires=sysplumber-media.service sysplumber-rw.service
Before=initrd-root-fs.target
OnFailure=emergency.target
OnFailureJobMode=replace-irreversibly

[Mount]
What=overlay
Where=/sysroot
Type=overlay
Options=lowerdir=/run/sysplumber/ro,upperdir=/run/sysplumber/rw/upper,workdir=/run/sysplumber/rw/work

[Install]
WantedBy=initrd-root-fs.target
"#
    .to_string();

    vec![
        ("/etc/systemd/system/sysplumber-media.service", media),
        ("/etc/systemd/system/sysplumber-rw.service", rw),
        ("/etc/systemd/system/sysroot.mount", sysroot),
    ]
}

/// The build-time half: what mkinitcpio must put in the image.
///
/// `add_binary` pulls in the binary *and its shared libraries*, which is
/// what makes a systemd initramfs work without the careful applet list the
/// busybox version needed.
///
/// The build hook. It refers to the units and the search script by
/// their paths in the target root, which `install` has already written,
/// and `mkinitcpio` runs the hook inside that root.
pub fn install_script(squashfs_path: &str) -> String {
    // Named so a future caller cannot install the units under one path
    // and have the hook add another.
    let _ = squashfs_path;

    r#"
# Build-time hook for the SystemPlumber live image.
#
# Puts what the systemd units need into the initramfs. mkinitcpio
# resolves binary and module dependencies automatically, so there is no
# applet or binary list to keep in step by hand.

build() {
    # Mounting the media, the squashfs and the overlay. These are util-linux
    # binaries, not busybox applets: `mount -t overlay` and iso9660 mount
    # options are the parts busybox's mount does not implement.
    add_binary /usr/bin/mount
    add_binary /usr/bin/umount
    add_binary /usr/bin/mkdir
    add_binary /usr/bin/mknod

    # Filesystems the media and root need. Named explicitly: `autodetect`
    # reads the *building* machine's hardware, which is not the target's.
    add_module isofs
    add_module squashfs
    add_module overlay
    add_module loop

    # iso9660's character set translations.
    add_module nls_base
    add_module nls_cp437
    add_module nls_ascii

    # Storage and optical drivers.
    #
    # This is the difference between a virtual machine and a laptop. QEMU
    # presents a disc through `ata_piix` (PIIX IDE), and the stock Arch
    # kernel has that built in - so an initramfs with no storage drivers
    # still finds the medium there. A real machine reaches the same disc
    # through AHCI, a PATA controller or the USB stack, none of which are
    # built in: without them `/proc/partitions` holds nothing but `loop`
    # and the boot gives up with "no media", which is what happened on
    # hardware.
    #
    # `autodetect` assembles this list on a *running* system; in a chroot
    # it would describe the builder, so the modules are named instead.
    # `mkinitcpio` ignores any that are built in or absent.
    add_module ahci
    add_module libahci
    add_module ata_piix
    add_module ata_generic
    add_module pata_acpi
    add_module pata_atiixp
    add_module pata_amd
    add_module pata_via
    add_module sata_nv
    add_module sata_sil
    add_module sata_via
    add_module sata_sis
    add_module sata_mv
    add_module sata_promise
    add_module sr_mod
    add_module cdrom
    add_module sd_mod

    # USB, for the stick this image is normally written to.
    add_module xhci_pci
    add_module ehci_pci
    add_module ohci_pci
    add_module uhci_hcd
    add_module usb_storage
    add_module uas

    # A shell, for the device search. It is a real script file, not an
    # `ExecStart=` one-liner: a multi-line `sh -c '...'` in a unit is
    # shell-fragile (backslash continuation is systemd's, not shell's,
    # and a `#` in the quoted program comments out the rest of it).
    add_binary /usr/bin/sh
    add_binary /usr/bin/sed
    add_binary /usr/bin/cat
    # The search polls: a medium that has not appeared yet is not absent.
    add_binary /usr/bin/sleep

    # The device search and the units.
    #
    # These are plain `add_file <path>` calls, and they work because the
    # hook runs inside the target's own chroot, where those files exist -
    # `flush bootstrap` installs them, and `flush image` runs `mkinitcpio`
    # there.
    #
    # The tempting `add_file - <dest> <mode>` (read from stdin) is what
    # mkinitcpio's own `systemd` hook uses, but it requires `/dev/stdin`
    # to be a *regular file*: with a pipe it is a FIFO and with a heredoc
    # it is an unlinked temp file, so every call fails with
    # "file not found: '/dev/stdin'" and the image is built without the
    # units. That failure is invisible in mkinitcpio's output, so the
    # units silently vanish from the boot.
    add_file /usr/lib/systemplumber/find-media /usr/lib/systemplumber/find-media 755
    add_file /etc/systemd/system/sysplumber-media.service
    add_file /etc/systemd/system/sysplumber-rw.service
    add_file /etc/systemd/system/sysroot.mount

    # Pull the units into the boot.
    #
    # `[Install] WantedBy=` does nothing here: it only takes effect when a
    # unit is *enabled*, and `add_file` copies the unit without creating
    # enablement symlinks. Without these, systemd reaches
    # `initrd-root-fs.target` with nothing wanted, never runs
    # `sysplumber-media`/`sysplumber-rw`, finds /sysroot empty, and
    # `initrd-switch-root` fails - which is exactly what the first
    # unit-based attempt did.
    #
    # A `.wants/` symlink is how systemd expresses "this target pulls in
    # that unit", and it needs no unit to be present to be created.
    add_symlink /etc/systemd/system/initrd-root-fs.target.wants/sysroot.mount \
        /etc/systemd/system/sysroot.mount
}

help() {
    cat <<HELPEOF
Finds the SystemPlumber live media with systemd units: mounts its
squashfs read-only, stacks a tmpfs overlay on it as the root filesystem,
then lets initrd-switch-root switch into it.
HELPEOF
}
"#
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: the units were added to the image but nothing pulled
    /// them in. `[Install] WantedBy=` is inert without `systemctl
    /// enable`, which mkinitcpio does not run, so systemd reached
    /// `initrd-root-fs.target` with an empty /sysroot and
    /// `initrd-switch-root` failed with "Failed to start Switch Root".
    #[test]
    fn the_units_are_pulled_into_the_boot() {
        let script = install_script("sysplumber/rootfs.squashfs");

        assert!(
            script.contains("add_symlink /etc/systemd/system/initrd-root-fs.target.wants/sysroot.mount"),
            "without this symlink the units never run: {script}"
        );

        // Pulling in sysroot.mount pulls in what it Requires=.
        let sysroot = unit_text("sysroot.mount");

        let requires = sysroot
            .lines()
            .find(|line| line.starts_with("Requires="))
            .unwrap_or_default();

        for dependency in ["sysplumber-media.service", "sysplumber-rw.service"] {
            assert!(
                requires.contains(dependency),
                "{dependency} must be started with the root: {requires}"
            );
        }
    }

    /// Regression: `xorriso -partition_offset 16` puts the ISO9660 volume
    /// at sector 16, so neither the bare device nor its first partition
    /// starts at the filesystem. The search passed `mount -t iso9660`
    /// with no offset, every candidate failed with "wrong fs type", and
    /// the unit gave up - with the medium in the drive.
    #[test]
    fn the_search_mounts_the_volume_at_its_real_offset() {
        let script = find_media_script("sysplumber/rootfs.squashfs");

        let expected = crate::image::ISO_PARTITION_OFFSET_BYTES;

        assert_eq!(expected, 16 * 2048, "16 sectors of 2048 bytes");

        assert!(
            script.contains(&format!("ISO_OFFSET={expected}")),
            "the offset must come from the builder's constant: {script}"
        );
        assert!(
            script.contains("loop,offset=$ISO_OFFSET"),
            "the volume has to be reached through the offset: {script}"
        );
    }

    /// The search must keep trying: a medium that has not appeared yet is
    /// not a medium that is absent, and the first pass runs while udev is
    /// still working.
    #[test]
    fn the_search_waits_for_the_medium() {
        let script = find_media_script("sysplumber/rootfs.squashfs");

        assert!(script.contains("TIMEOUT="), "{script}");
        assert!(script.contains("while [ \"$elapsed\" -lt \"$TIMEOUT\" ]"), "{script}");
        assert!(script.contains("\"$SLEEP\" 1"), "{script}");
    }

    /// Temporary: dump the rendered find-media script for shell checks.
    #[test]
    fn tmp_dump_find_media() {
        let _ = std::fs::write(
            "/tmp/find-media.sh",
            find_media_script("sysplumber/rootfs.squashfs"),
        );
    }

    /// The build hook must declare every module the runtime needs. A
    /// missing `add_module` is a boot that fails later, at mount time.
    #[test]
    fn the_build_hook_declares_the_needed_modules() {
        let script = install_script("sysplumber/rootfs.squashfs");

        for module in ["isofs", "squashfs", "overlay", "loop", "nls_cp437"] {
            assert!(
                script.contains(&format!("add_module {module}")),
                "module {module} is not declared in the build hook"
            );
        }
    }

    /// Same for binaries: `add_binary` is what pulls their libraries in,
    /// which is the whole reason a systemd initramfs works.
    #[test]
    fn the_build_hook_declares_the_needed_binaries() {
        let script = install_script("sysplumber/rootfs.squashfs");

        for binary in ["mount", "umount", "mkdir", "mknod"] {
            assert!(
                script.contains(&format!("add_binary /usr/bin/{binary}")),
                "binary {binary} is not declared in the build hook"
            );
        }
    }

    /// The media search must read `/proc/partitions`.
    ///
    /// Regression: the busybox version globbed `/dev`, and an unmatched
    /// glob stays literal in shell - so the scan was a no-op on hardware
    /// whose devtmpfs had no nodes. `/proc/partitions` is the kernel's own
    /// answer and cannot be empty-but-forgotten.
    #[test]
    fn the_media_search_reads_proc_partitions_not_globs() {
        let script = find_media_script("sysplumber/rootfs.squashfs");

        assert!(script.contains("/proc/partitions"), "{script}");

        for glob in ["/dev/sd*", "/dev/sr*", "/dev/vd*"] {
            assert!(
                !script.contains(glob),
                "{glob} matches nothing when /dev has no nodes: {script}"
            );
        }
    }

    /// The search script is shell that runs as root in the initramfs, so
    /// it must at least be valid shell. A syntax error here is a boot
    /// that dies with a message nobody wrote.
    #[test]
    fn the_media_search_is_valid_shell() {
        let directory = std::env::temp_dir().join(format!(
            "systemplumber-findmedia-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        std::fs::create_dir_all(&directory).unwrap();

        let path = directory.join("find-media");
        std::fs::write(&path, find_media_script("sysplumber/rootfs.squashfs")).unwrap();

        let status = std::process::Command::new("sh").arg("-n").arg(&path).status();

        let _ = std::fs::remove_dir_all(&directory);

        if let Ok(status) = status {
            assert!(status.success(), "find-media is not valid shell");
        }
    }

    /// Regression, and the actual "works in a VM, not on a laptop" bug.
    ///
    /// QEMU presents its disc through `ata_piix`, which the stock Arch
    /// kernel has built in, so a live initramfs with *no* storage drivers
    /// still mounts the medium there. A real machine's disc arrives
    /// through AHCI, a PATA controller or the USB stack, all of which are
    /// modules: without them `/proc/partitions` lists nothing but `loop`
    /// and the boot reports "no media" with the disc inserted.
    #[test]
    fn the_build_hook_declares_real_hardware_storage_drivers() {
        let script = install_script("sysplumber/rootfs.squashfs");

        for module in ["ahci", "ata_piix", "ata_generic", "pata_acpi", "sr_mod", "cdrom", "sd_mod"]
        {
            assert!(
                script.contains(&format!("add_module {module}")),
                "{module} is not declared, so the medium is unreachable on real hardware"
            );
        }

        // The stick this image is normally written to.
        assert!(script.contains("add_module usb_storage"), "{script}");
    }

    /// The live root must come from systemd, not from a script of ours.
    ///
    /// `systemd-fstab-generator` builds `sysroot.mount` from `root=` on the
    /// kernel command line, and a live medium has no such device. The unit
    /// in `/etc/systemd/system` overrides it because that directory comes
    /// earlier in the unit search path than `/run/systemd/generator`.
    #[test]
    fn sysroot_is_an_overlay_unit_in_etc() {
        let sysroot = unit_text("sysroot.mount");

        assert!(sysroot.contains("Where=/sysroot"), "{sysroot}");
        assert!(sysroot.contains("Type=overlay"), "{sysroot}");
        assert!(
            sysroot.contains("lowerdir=/run/sysplumber/ro"),
            "the squashfs must be the lower layer: {sysroot}"
        );
        assert!(
            sysroot.contains("upperdir=/run/sysplumber/rw/upper"),
            "the tmpfs must be the writable layer: {sysroot}"
        );
        assert!(
            sysroot.contains("workdir=/run/sysplumber/rw/work"),
            "workdir must be on the same filesystem as upperdir: {sysroot}"
        );
    }

    /// The units have to be ordered, or systemd reaches the switch-root
    /// target with nothing mounted.
    #[test]
    fn the_units_are_ordered_against_the_root() {
        let media = unit_text("sysplumber-media.service");
        let rw = unit_text("sysplumber-rw.service");
        let sysroot = unit_text("sysroot.mount");

        assert!(media.contains("Before=sysroot.mount"), "{media}");
        assert!(rw.contains("Before=sysroot.mount"), "{rw}");

        assert!(
            sysroot.contains("Requires=sysplumber-media.service"),
            "the root cannot be mounted without the squashfs: {sysroot}"
        );
        assert!(
            sysroot.contains("After=sysplumber-media.service"),
            "{sysroot}"
        );
        assert!(
            sysroot.contains("Before=initrd-root-fs.target"),
            "the switch happens at initrd-root-fs.target: {sysroot}"
        );

        // Udev must have run before a device exists to mount - and it
        // must be a unit that is actually in the initramfs:
        // `systemd-udev-settle.service` is not, and `After=` on a
        // missing unit is silently ignored.
        assert!(
            media.contains("After=systemd-udev-trigger.service"),
            "the search must wait for udev to populate /dev: {media}"
        );
        assert!(
            !media.lines().any(|line| line
                .trim_start()
                .starts_with("After=")
                && line.contains("systemd-udev-settle")),
            "udev-settle is not in the initramfs, so it is not a dependency: {media}"
        );
    }

    /// A failed unit must end at systemd's emergency target, where the
    /// message is visible, instead of a silent PID-1 death.
    #[test]
    fn failures_end_at_the_emergency_target() {
        for name in [
            "sysplumber-media.service",
            "sysplumber-rw.service",
            "sysroot.mount",
        ] {
            let unit = unit_text(name);

            assert!(
                unit.contains("OnFailure=emergency.target"),
                "{name} would fail silently: {unit}"
            );
        }
    }

    /// The media is read-only; the write layer is memory. Restating that
    /// as a test keeps a careless edit from making the live system write
    /// to the medium, or from persisting across a reboot.
    #[test]
    fn the_medium_is_read_only_and_the_write_layer_is_a_tmpfs() {
        let media = unit_text("sysplumber-media.service");
        let rw = unit_text("sysplumber-rw.service");
        let search = find_media_script("sysplumber/rootfs.squashfs");

        assert!(
            search.contains("-t iso9660 -o ro"),
            "the medium must be mounted read-only: {search}"
        );
        assert!(media.contains("mount -t squashfs -o ro"), "{media}");
        assert!(rw.contains("mount -t tmpfs"), "{rw}");
    }

    /// Units are not scripts: the hook must not `add_runscript` anything,
    /// and the units must be copied in as files.
    #[test]
    fn there_is_no_custom_runtime_script_any_more() {
        let script = install_script("sysplumber/rootfs.squashfs");

        for line in script.lines() {
            let line = line.trim();

            if line.starts_with('#') {
                continue;
            }

            assert!(
                !line.contains("add_runscript"),
                "the boot is systemd's, not a hand-written hook: {line}"
            );
        }

        for name in [
            "sysplumber-media.service",
            "sysplumber-rw.service",
            "sysroot.mount",
        ] {
            assert!(
                script.contains(&format!("add_file /etc/systemd/system/{name}")),
                "{name} is not put in the image: {script}"
            );
        }

        assert!(
            script.contains("add_file /usr/lib/systemplumber/find-media"),
            "the device search is not in the image: {script}"
        );

        // `add_file -` reads /dev/stdin, which is not a regular file
        // under either a pipe or a heredoc in the target's chroot: every
        // such call fails with "file not found" and the image is built
        // without the units, silently.
        for line in script.lines() {
            let line = line.trim();

            if let Some(rest) = line.strip_prefix("add_file ")
                && rest.starts_with('-')
            {
                panic!("add_file - cannot work here; name the file instead: {line}");
            }
        }
    }

    /// `unit_text` finds one of the generated units by its file name.
    fn unit_text(name: &str) -> String {
        units("sysplumber/rootfs.squashfs")
            .into_iter()
            .find(|(path, _)| path.ends_with(name))
            .map(|(_, content)| content)
            .unwrap_or_else(|| panic!("{name} is not generated"))
    }

    /// The hook is useless without the preset that builds an image from
    /// it, and `mkinitcpio` only knows a preset by its name.
    #[test]
    fn the_preset_builds_a_separate_image() {
        assert_eq!(preset_name(), "sysplumber-live");
        assert!(
            LIVE_INITRAMFS.contains("sysplumber-live"),
            "the live image must not overwrite the installed one: {LIVE_INITRAMFS}"
        );
        assert_ne!(
            LIVE_INITRAMFS, "/boot/initramfs-linux.img",
            "the live preset must not replace the installed system's image"
        );
    }

    /// `install` writes a preset whose kernel path comes from the target,
    /// so a system whose kernel is named something other than `linux`
    /// still gets a working `mkinitcpio -p sysplumber-live`.
    #[test]
    fn the_preset_names_the_targets_own_kernel() {
        let directory = std::env::temp_dir().join(format!(
            "systemplumber-preset-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        let root = Root::new(&directory);
        root.create_layout().unwrap();

        std::fs::create_dir_all(root.join("/etc/mkinitcpio.d")).unwrap();
        std::fs::write(
            root.join("/etc/mkinitcpio.d/linux-lts.preset"),
            "ALL_kver=\"/boot/vmlinuz-linux-lts\"\nPRESETS=('default')\n",
        )
        .unwrap();

        install(&root, "sysplumber/rootfs.squashfs").unwrap();

        let preset = std::fs::read_to_string(root.join("/etc/mkinitcpio.d/sysplumber-live.preset"))
            .expect("the preset must be written");

        assert!(
            preset.contains("ALL_kver=\"/boot/vmlinuz-linux-lts\""),
            "the preset must boot the installed kernel: {preset}"
        );
        assert!(preset.contains(LIVE_INITRAMFS), "{preset}");
        assert!(preset.contains("PRESETS=('default')"), "{preset}");

        let _ = std::fs::remove_dir_all(&directory);
    }

    /// The squashfs path is substituted, not hardcoded, so the builder and
    /// the units cannot disagree about where the image lives.
    #[test]
    fn the_squashfs_path_comes_from_the_caller() {
        let media = units("custom/path.img")
            .into_iter()
            .find(|(path, _)| path.ends_with("sysplumber-media.service"))
            .map(|(_, content)| content)
            .unwrap();

        assert!(media.contains("custom/path.img"), "{media}");
    }

    /// The hook must be installed executable (mkinitcpio only sources
    /// hooks it can read as scripts) and the units must be installed
    /// *not* executable (they are unit files, not programs).
    #[test]
    fn the_hook_and_the_units_are_installed_into_the_root() {
        let directory = std::env::temp_dir().join(format!(
            "systemplumber-hook-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        let root = Root::new(&directory);
        root.create_layout().unwrap();

        install(&root, "sysplumber/rootfs.squashfs").unwrap();

        assert!(root.join(INSTALL_HOOK).is_file());

        for (path, _) in units("sysplumber/rootfs.squashfs") {
            assert!(root.join(path).is_file(), "{path} was not installed");
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mode = |path: &str| {
                std::fs::metadata(root.join(path))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777
            };

            assert_eq!(mode(INSTALL_HOOK), 0o755, "the hook must be executable");
            assert_eq!(
                mode("/etc/systemd/system/sysroot.mount"),
                0o644,
                "a unit file must not be executable"
            );
        }

        let _ = std::fs::remove_dir_all(&directory);
    }
}

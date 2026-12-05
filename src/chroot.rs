//! Running commands *inside* a target root.
//!
//! Generating an initramfs (`mkinitcpio -P`), building locales and
//! running any `[[bootstrap.commands]]` entry means executing the
//! target's own binaries with the target's own libraries - there is no
//! way around a chroot. `flush` does it itself (bind-mounting `/proc`,
//! `/sys` and `/dev` for the duration) rather than telling the user to
//! run `arch-chroot`, because an install that stops halfway for a shell
//! prompt is exactly what a package manager should avoid.
//!
//! Requirements, reported up front instead of failing obscurely:
//!
//! * root (mounting, `chroot(2)`),
//! * a target with a working `/bin/sh`.

use std::path::Path;
use std::process::Command;

use crate::bootstrap::{BootstrapConfig, CommandSpec};
use crate::root::Root;

/// What happened to a command.
#[derive(Debug)]
pub enum Outcome {
    /// The command ran and exited successfully.
    Ran,

    /// The command could not run because the target is not yet runnable.
    Skipped(String),

    /// The command ran and failed.
    Failed { status: i32 },
}

/// The virtual filesystems a chroot needs, and how to provide each: a
/// real bind mount for directories, a copy for the host resolver (which
/// is a single file, not a mount).
enum Attachment {
    Bind,
    Copy,
}

/// Mount the virtual filesystems a chroot needs, run `body`, unmount.
///
/// The mounts are removed in every case, including when `body` fails, so
/// a failed bootstrap never leaves stale bind mounts behind. Copied
/// files are truncated instead of unmounted - trying to `umount` a file
/// that was never mounted is how a spurious warning appears after every
/// run.
pub fn with_target_environment<T>(
    root: &Root,
    body: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let mut mounts: Vec<std::path::PathBuf> = Vec::new();
    let mut copies: Vec<std::path::PathBuf> = Vec::new();

    let result = (|| -> anyhow::Result<T> {
        for (source, target, attachment) in [
            ("/proc", "/proc", Attachment::Bind),
            ("/sys", "/sys", Attachment::Bind),
            ("/dev", "/dev", Attachment::Bind),
            // The host's resolver is what resolves mirror names while
            // packages are installed inside the target.
            ("/etc/resolv.conf", "/etc/resolv.conf", Attachment::Copy),
        ] {
            let target = root.join(target);

            match attachment {
                Attachment::Copy => {
                    if let Some(parent) = target.parent() {
                        std::fs::create_dir_all(parent)?;
                    }

                    std::fs::write(&target, std::fs::read(source)?)?;
                    copies.push(target);
                }

                Attachment::Bind => {
                    if is_mountpoint(&target) {
                        continue;
                    }

                    std::fs::create_dir_all(&target)?;

                    mount(source, &target)?;
                    mounts.push(target);
                }
            }
        }

        body()
    })();

    // Unmount newest-first; failures are reported but must not mask the
    // real error from `body`.
    for target in mounts.into_iter().rev() {
        if let Err(error) = umount(&target) {
            eprintln!("warning: could not unmount {}: {error}", target.display());
        }
    }

    // Restore whatever the target had: an empty file is the honest
    // result, since the host's resolver must not leak into a system
    // that is meant to configure its own.
    for target in copies.into_iter().rev() {
        let _ = std::fs::write(&target, b"");
    }

    result
}

/// `flush --chroot`: run one command line inside `root`.
pub fn run(root: &Root, command: &str) -> anyhow::Result<Outcome> {
    let Some(shell) = target_shell(root) else {
        return Ok(Outcome::Skipped(format!(
            "{} has no /bin/sh; install a base system before running commands in it",
            root.path().display()
        )));
    };

    let status = with_target_environment(root, || {
        let mut invocation = Command::new("chroot");

        invocation.arg(root.path());

        // `env` is a separate binary that a minimal busybox root does
        // not have; `/bin/sh` is what every root has by definition, so
        // the environment is set through it.
        invocation.args([
            &shell,
            "-c",
            &format!(
                "PATH=/usr/local/sbin:/usr/local/bin:/usr/bin:/bin; \
                 export PATH; HOME=/root; export HOME; {command}"
            ),
        ]);

        Ok(invocation.status()?)
    })?;

    Ok(if status.success() {
        Outcome::Ran
    } else {
        Outcome::Failed {
            status: status.code().unwrap_or(-1),
        }
    })
}

/// The shell a target root can be entered with, if it has one.
///
/// `symlink_metadata`, not `exists`: on a real Arch root `/bin` is a
/// symlink into `/usr`, and `exists()` would resolve it against the host.
pub fn target_shell(root: &Root) -> Option<String> {
    ["/bin/sh", "/usr/bin/sh"]
        .into_iter()
        .find(|path| root.join(path).symlink_metadata().is_ok())
        .map(str::to_string)
}

/// Can this root run its own programs?
pub fn can_run(root: &Root) -> bool {
    target_shell(root).is_some()
}

/// Run every configured `[[bootstrap.commands]]` entry, in order.
///
/// A failure stops the sequence - later commands usually depend on
/// earlier ones - and is returned so the caller can report a bootstrap
/// failure rather than a warning.
pub fn run_steps(
    root: &Root,
    config: &BootstrapConfig,
    dry_run: bool,
) -> anyhow::Result<Vec<String>> {
    let mut log = Vec::new();

    for CommandSpec { command, requires } in &config.bootstrap.commands {
        let missing: Vec<&str> = requires
            .iter()
            .map(String::as_str)
            .filter(|path| !root.join(*path).exists())
            .collect();

        if !missing.is_empty() {
            log.push(format!(
                "skipped `{command}`: missing {}",
                missing.join(", ")
            ));

            continue;
        }

        if dry_run {
            log.push(format!("would run `{command}`"));
            continue;
        }

        match run(root, command)? {
            Outcome::Ran => log.push(format!("ran `{command}`")),

            Outcome::Skipped(reason) => log.push(format!("skipped `{command}`: {reason}")),

            Outcome::Failed { status } => {
                anyhow::bail!("`{command}` failed with exit status {status} inside the target")
            }
        }
    }

    // Commands whose failure is acceptable (an already-configured
    // system, a hook that is not installed): a failure is logged, not
    // fatal, because the caller explicitly said so.
    for command in &config.bootstrap.optional_commands {
        if dry_run {
            log.push(format!("would run (optional) `{command}`"));
            continue;
        }

        match run(root, command)? {
            Outcome::Ran => log.push(format!("ran `{command}`")),

            Outcome::Skipped(reason) => log.push(format!("skipped `{command}`: {reason}")),

            Outcome::Failed { status } => {
                log.push(format!("`{command}` failed (optional, status {status})"))
            }
        }
    }

    Ok(log)
}

/// Run every configured `[[chroot-script]]`, in order.
///
/// Each script is written into the target (under
/// `/var/lib/systemplumber/scripts/`) and executed there with
/// `/bin/sh -eu`, so a failure points at the file that failed instead of
/// at a one-line summary of everything that ran.
///
/// `required = false` downgrades a failure to a logged warning.
pub fn run_scripts(
    root: &Root,
    config: &BootstrapConfig,
    dry_run: bool,
) -> anyhow::Result<Vec<String>> {
    let mut log = Vec::new();

    for script in &config.bootstrap.chroot_scripts {
        let name = if script.name.trim().is_empty() {
            format!("script-{}", log.len() + 1)
        } else {
            script.name.trim().to_string()
        };

        let missing: Vec<&str> = script
            .requires
            .iter()
            .map(String::as_str)
            .filter(|path| !root.join(*path).exists())
            .collect();

        if !missing.is_empty() {
            let reason = format!("skipped `{name}`: missing {}", missing.join(", "));

            if script.required {
                anyhow::bail!("{reason}");
            }

            log.push(reason);

            continue;
        }

        if dry_run {
            log.push(format!("would run script `{name}`"));

            continue;
        }

        // Scripts live in the target, which is also where a user would
        // look for them afterwards: keeping them makes a failed install
        // debuggable without re-running the whole bootstrap.
        let path = format!("/var/lib/systemplumber/scripts/{name}.sh");

        let destination = root.join(&path);

        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }

        std::fs::write(&destination, &script.script)?;

        println!("  running script {name} ({path})");

        let outcome = run(root, &format!("/bin/sh -eu {path}"))?;

        match outcome {
            Outcome::Ran => log.push(format!("ran script `{name}`")),

            Outcome::Skipped(reason) => {
                if script.required {
                    anyhow::bail!("cannot run script `{name}`: {reason}");
                }

                log.push(format!("skipped script `{name}`: {reason}"));
            }

            Outcome::Failed { status } => {
                let message = format!(
                    "script `{name}` failed with exit status {status} (kept at {path} for inspection)"
                );

                if script.required {
                    anyhow::bail!("{message}");
                }

                log.push(message);
            }
        }
    }

    Ok(log)
}

/// Whether `path` is already a mountpoint (so we do not mount twice).
fn is_mountpoint(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;

        // Same device numbers as the parent means "not a separate
        // mount".
        let Some(parent) = path.parent() else {
            return false;
        };

        match (std::fs::metadata(path), std::fs::metadata(parent)) {
            (Ok(child), Ok(parent)) => child.dev() != parent.dev(),
            _ => false,
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        false
    }
}

fn mount(source: &str, target: &Path) -> anyhow::Result<()> {
    let status = Command::new("mount")
        .arg("--bind")
        .arg(source)
        .arg(target)
        .status()?;

    if !status.success() {
        anyhow::bail!(
            "mount --bind {source} {} failed; commands inside the target need root",
            target.display()
        );
    }

    Ok(())
}

fn umount(target: &Path) -> anyhow::Result<()> {
    let status = Command::new("umount").arg(target).status()?;

    if !status.success() {
        anyhow::bail!("umount failed");
    }

    Ok(())
}

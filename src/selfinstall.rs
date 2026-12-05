//! Installing `flush` into the root it just built.
//!
//! A root filesystem with no package manager is a dead end: the first
//! thing anyone does on a new system is install something. `pacstrap`
//! copies pacman in for exactly this reason, and `flush` copies itself
//! for the same one.
//!
//! There are two audiences, so there are two records:
//!
//! * **SystemPlumber** - an entry in its own database
//!   (`/var/lib/systemplumber/local/flush`), so `flush list`, `remove`
//!   and `update` treat it like any other package.
//! * **pacman, when present** - a matching
//!   `/var/lib/pacman/local/flush-<version>/` entry, so
//!   `pacman -Qo /usr/bin/flush` answers instead of reporting the file
//!   as unowned.
//!
//! The binary is copied, never moved, and the copy is made from the
//! *running* executable rather than `argv[0]`, which is what makes it
//! work when `flush` was reached through a symlink on `$PATH`.

use std::io::Write;
use std::path::Path;

use crate::root::Root;

/// Name the binary is installed as inside the target.
pub const BINARY_NAME: &str = "flush";

/// Where it is installed.
pub const BINARY_PATH: &str = "/usr/bin/flush";

/// What an install did, for the report.
#[derive(Debug, Default)]
pub struct Installed {
    /// Root-relative path of the binary.
    pub binary: String,

    /// Whether a pacman record was written as well.
    pub pacman_record: bool,

    /// Size in bytes, so the caller can mention it.
    pub bytes: u64,
}

/// Copy the running `flush` into `root`.
///
/// `version` is the crate version; it goes into both database records.
pub fn install(root: &Root, version: &str) -> anyhow::Result<Installed> {
    let executable = std::env::current_exe()
        .map_err(|error| anyhow::anyhow!("cannot locate the running executable: {error}"))?;

    let data = std::fs::read(&executable)
        .map_err(|error| anyhow::anyhow!("cannot read {}: {error}", executable.display()))?;

    // Captured before any directory is created: afterwards these exist,
    // and there is no way to tell them from directories the distribution
    // shipped.
    let created = Created {
        usr: !root.join("/usr").is_dir(),
        usr_bin: !root.join("/usr/bin").is_dir(),
    };

    let destination = root.join(BINARY_PATH);

    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // Written through a temporary sibling then renamed, so an interrupted
    // bootstrap never leaves a truncated binary that still executes.
    let temporary = destination.with_extension("systemplumber-part");

    {
        let mut file = std::fs::File::create(&temporary)?;

        file.write_all(&data)?;
        file.sync_all()?;
    }

    set_mode(&temporary, 0o755)?;

    std::fs::rename(&temporary, &destination)?;

    let mut installed = Installed {
        binary: BINARY_PATH.to_string(),
        pacman_record: false,
        bytes: data.len() as u64,
    };

    record_in_systemplumber(root, version, &data, created)?;

    // Only claim pacman ownership on a root that actually has pacman:
    // writing `/var/lib/pacman` into a Debian root would be a lie that
    // confuses that distribution's own tooling.
    if root.join("/var/lib/pacman/local").is_dir() {
        record_in_pacman(root, version, &data)?;
        installed.pacman_record = true;
    }

    Ok(installed)
}

/// SystemPlumber's own record, in the format `installed.rs` reads.
///
/// `created` says whether this install had to create `/usr` and
/// `/usr/bin`. It is captured by the caller *before* anything is
/// written, because after `install` has run those directories exist and
/// can no longer be told apart from ones the distribution shipped.
fn record_in_systemplumber(
    root: &Root,
    version: &str,
    data: &[u8],
    created: Created,
) -> anyhow::Result<()> {
    let directory = crate::installed::InstalledDatabase::directory(root).join(BINARY_NAME);

    std::fs::create_dir_all(&directory)?;

    // `/usr/bin` belongs to the distribution's `filesystem` package on a
    // real root. Claiming it would make `flush remove flush` try to
    // delete a directory the whole system lives in.
    let mut files = vec![BINARY_PATH.to_string()];

    if created.usr_bin {
        files.push("/usr/bin".to_string());
    }

    if created.usr {
        files.push("/usr".to_string());
    }

    let record = crate::installed::InstalledPackage {
        name: BINARY_NAME.to_string(),
        version: format!("{version}-1"),
        architecture: std::env::consts::ARCH.to_string(),
        repository: Some("systemplumber".to_string()),
        dependencies: Vec::new(),
        files,
        checksums: std::collections::BTreeMap::from([(
            BINARY_PATH.to_string(),
            hex(&sha256(data)),
        )]),
    };

    std::fs::write(
        directory.join("info.toml"),
        toml::to_string_pretty(&record)?,
    )?;

    Ok(())
}

/// Which parent directories this install had to create itself.
#[derive(Debug, Clone, Copy)]
struct Created {
    usr: bool,
    usr_bin: bool,
}

/// A pacman `local` database entry, so `pacman -Qo` and `pacman -Ql`
/// describe the file this tool installed.
fn record_in_pacman(root: &Root, version: &str, data: &[u8]) -> anyhow::Result<()> {
    let version = format!("{version}-1");

    let directory = root
        .join("/var/lib/pacman/local")
        .join(format!("{BINARY_NAME}-{version}"));

    std::fs::create_dir_all(&directory)?;

    let checksum = hex(&sha256(data));

    let desc = format!(
        "%NAME%\n{BINARY_NAME}\n\n\
         %VERSION%\n{version}\n\n\
         %BASE%\n{BINARY_NAME}\n\n\
         %DESC%\nSystemPlumber package and system manager\n\n\
         %ARCH%\n{arch}\n\n\
         %SIZE%\n{size}\n\n\
         %PACKAGER%\nSystemPlumber\n",
        arch = std::env::consts::ARCH,
        size = data.len(),
    );

    let files = format!("%FILES%\nusr/\nusr/bin/\nusr/bin/{BINARY_NAME}\n");

    let mtree = format!(
        "#mtree\n\
         /set type=file uid=0 gid=0 mode=644\n\
         ./usr time=0.0 mode=755 type=dir\n\
         ./usr/bin time=0.0 mode=755 type=dir\n\
         ./usr/bin/{BINARY_NAME} time=0.0 mode=755 size={size} sha256digest={checksum}\n",
        size = data.len(),
    );

    std::fs::write(directory.join("desc"), desc)?;
    std::fs::write(directory.join("files"), files)?;
    std::fs::write(directory.join("mtree"), mtree)?;

    // pacman needs an ALPM database version file at the root of
    // `local/`; without it the directory is ignored and every record in
    // it is inert.
    let db_version = root.join("/var/lib/pacman/local/ALPM_DB_VERSION");

    if !db_version.exists() {
        std::fs::write(&db_version, "9\n")?;
    }

    Ok(())
}

fn sha256(data: &[u8]) -> Vec<u8> {
    use sha2::Digest;

    sha2::Sha256::digest(data).to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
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

/// The running binary's version, as compiled in.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn install_into(root: &Root) -> Installed {
        root.create_layout().unwrap();

        install(root, "0.1.0").unwrap()
    }

    #[test]
    fn the_binary_lands_in_the_target_as_an_executable_copy() {
        let temp = TempRoot::new();

        let root = Root::new(temp.path());

        let installed = install_into(&root);

        assert_eq!(installed.binary, "/usr/bin/flush");

        let binary = root.join(BINARY_PATH);

        assert!(binary.is_file(), "binary was not written");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mode = binary.metadata().unwrap().permissions().mode() & 0o777;

            assert_eq!(mode, 0o755, "installed binary is not executable");
        }

        // A real copy of some executable, not an empty file.
        assert!(
            installed.bytes > 1024,
            "installed binary is suspiciously small"
        );
        assert_eq!(installed.bytes, std::fs::metadata(&binary).unwrap().len());

        // The intermediate file must not survive.
        assert!(!binary.with_extension("systemplumber-part").exists());
    }

    /// `flush list` and `remove` read this database, so a self-install
    /// that skipped it would leave a file nothing owns.
    #[test]
    fn it_is_recorded_in_systemplumbers_own_database() {
        let temp = TempRoot::new();

        let root = Root::new(temp.path());

        install_into(&root);

        let database = crate::installed::InstalledDatabase::load(&root).unwrap();

        let record = database.get("flush").expect("flush is not recorded");

        assert_eq!(record.version, "0.1.0-1");
        assert_eq!(record.repository.as_deref(), Some("systemplumber"));
        assert!(record.files.contains(&BINARY_PATH.to_string()));

        // The recorded checksum must match what is on disk, or `remove`
        // would refuse to delete a file it just installed.
        let data = std::fs::read(root.join(BINARY_PATH)).unwrap();

        assert_eq!(
            record.checksums.get(BINARY_PATH).map(String::as_str),
            Some(hex(&sha256(&data)).as_str())
        );
    }

    /// `/usr/bin` belongs to the distribution's `filesystem` package on
    /// a real root. Claiming it would make `flush remove flush` try to
    /// delete a directory the whole system lives in.
    #[test]
    fn pre_existing_directories_are_not_claimed() {
        let temp = TempRoot::new();

        let root = Root::new(temp.path());

        root.create_layout().unwrap();
        std::fs::create_dir_all(root.join("/usr/bin")).unwrap();

        install(&root, "0.1.0").unwrap();

        let database = crate::installed::InstalledDatabase::load(&root).unwrap();
        let record = database.get("flush").unwrap();

        assert!(
            !record.files.contains(&"/usr/bin".to_string()),
            "claimed a pre-existing directory: {:?}",
            record.files
        );
    }

    /// A directory-only root has no distribution packages to conflict
    /// with, so the directories this install creates are its own.
    #[test]
    fn directories_it_creates_are_owned() {
        let temp = TempRoot::new();

        let root = Root::new(temp.path());

        root.create_layout().unwrap();
        std::fs::remove_dir_all(root.join("/usr")).unwrap();

        install(&root, "0.1.0").unwrap();

        let database = crate::installed::InstalledDatabase::load(&root).unwrap();
        let record = database.get("flush").unwrap();

        assert!(
            record.files.contains(&"/usr/bin".to_string()),
            "{:?}",
            record.files
        );
    }

    /// On an Arch root pacman must agree that it owns `/usr/bin/flush`,
    /// otherwise `pacman -Qo` blames no package for the file and a later
    /// `pacman -Syu` can overwrite it silently.
    #[test]
    fn a_pacman_record_is_written_when_pacman_is_present() {
        let temp = TempRoot::new();

        let root = Root::new(temp.path());

        root.create_layout().unwrap();
        std::fs::create_dir_all(root.join("/var/lib/pacman/local")).unwrap();

        let installed = install(&root, "0.1.0").unwrap();

        assert!(installed.pacman_record);

        let record = root.join("/var/lib/pacman/local/flush-0.1.0-1");

        let desc = std::fs::read_to_string(record.join("desc")).unwrap();

        assert!(desc.contains("%NAME%\nflush\n"), "{desc}");
        assert!(desc.contains("%VERSION%\n0.1.0-1\n"), "{desc}");

        let files = std::fs::read_to_string(record.join("files")).unwrap();

        assert!(files.contains("usr/bin/flush"), "{files}");

        // pacman ignores `local/` entirely without this file.
        assert!(root.join("/var/lib/pacman/local/ALPM_DB_VERSION").is_file());
    }

    /// A Debian root must not grow a `/var/lib/pacman` tree.
    #[test]
    fn no_pacman_record_without_pacman() {
        let temp = TempRoot::new();

        let root = Root::new(temp.path());

        let installed = install_into(&root);

        assert!(!installed.pacman_record);
        assert!(!root.join("/var/lib/pacman").exists());
    }

    #[test]
    fn installing_twice_replaces_the_binary_cleanly() {
        let temp = TempRoot::new();

        let root = Root::new(temp.path());

        install_into(&root);
        install(&root, "0.2.0").unwrap();

        let database = crate::installed::InstalledDatabase::load(&root).unwrap();

        assert_eq!(database.packages.len(), 1, "the record was duplicated");
        assert_eq!(database.get("flush").unwrap().version, "0.2.0-1");
    }

    struct TempRoot(std::path::PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "systemplumber-selfinstall-{}-{}",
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

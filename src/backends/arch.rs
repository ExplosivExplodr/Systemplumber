use std::io::Cursor;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tar::{Archive, EntryType};

use crate::mirror::MirrorClient;
use crate::mirror_selector::MirrorSelector;
use crate::mirrorlist::MirrorList;
use crate::package::Package;
use crate::root::Root;

pub struct ArchBackend {
    mirrorlist: MirrorList,
    repository: String,
    architecture: String,
}

/// What an install put on disk.
#[derive(Debug, Default)]
pub struct Extracted {
    /// Root-relative paths, directories included.
    pub files: Vec<String>,

    /// SHA-256 of each regular file, keyed by the same root-relative path.
    pub checksums: std::collections::BTreeMap<String, String>,
}

impl ArchBackend {
    pub fn new(
        mirrorlist: MirrorList,
        repository: impl Into<String>,
        architecture: impl Into<String>,
    ) -> Self {
        Self {
            mirrorlist,
            repository: repository.into(),
            architecture: architecture.into(),
        }
    }

    /// Download, verify and extract `package`, returning every path it
    /// created inside `root` (root-relative, e.g. `/usr/bin/busybox`) and
    /// the SHA-256 of each regular file.
    pub fn install(&self, root: &Root, package: &Package) -> anyhow::Result<Extracted> {
        let cache = crate::cache::cache_directory(root);

        let archive = self.load_archive(package, &cache)?;

        extract_package(root, &archive)
    }

    /// Fetch `package` into `cache`, returning its size in bytes.
    ///
    /// This is what the parallel prefetcher calls. Concurrent calls for
    /// *different* packages are safe: each writes a distinct file named
    /// after its checksum, and the rename at the end is atomic.
    pub fn download_to_cache(&self, package: &Package, cache: &Path) -> anyhow::Result<usize> {
        let archive = self.load_archive(package, cache)?;

        Ok(archive.len())
    }

    /// The verified archive bytes for `package`, from the cache when
    /// possible.
    ///
    /// A cache hit still costs a SHA-256 pass: the file name says what it
    /// should contain, and a truncated leftover from an interrupted run
    /// would otherwise be extracted as if it were valid.
    fn load_archive(&self, package: &Package, cache: &Path) -> anyhow::Result<Vec<u8>> {
        let expected_checksum = checksum_of(package)?;

        let cached = cache.join(format!("{expected_checksum}.pkg"));

        if let Ok(data) = std::fs::read(&cached)
            && verify_bytes(&data, &expected_checksum).is_ok()
        {
            return Ok(data);
        }

        let data = self.download(package)?;

        // Cache writes are best-effort: a read-only root, or a full disk,
        // must not fail an install that already has the bytes.
        if let Err(error) = write_cache(&cached, &data) {
            eprintln!("warning: could not cache {}: {error}", package.name);
        }

        Ok(data)
    }

    /// Walk the mirrorlist until a payload that matches the advertised
    /// checksum arrives.
    fn download(&self, package: &Package) -> anyhow::Result<Vec<u8>> {
        let filename = package
            .filename
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("package {} has no payload filename", package.name))?;

        let expected_checksum = checksum_of(package)?;

        // Mirrors are not guaranteed to be complete: a mirror that
        // predates a package, or serves only some repositories, answers
        // 404 for it. Walk the mirrorlist until one delivers a payload
        // whose checksum matches, and report every failure otherwise.
        //
        // The path is resolved *per mirror* because layout templates and
        // the architecture they substitute can differ between mirrors
        // (an Arch mirror and a Debian mirror in one list).
        let client = MirrorClient::for_mirrorlist(&self.mirrorlist)?;

        let mut failures: Vec<String> = Vec::new();
        let mut tried: Vec<&str> = Vec::new();

        let data = loop {
            let mirror = match MirrorSelector::select_excluding(&self.mirrorlist, "", &tried) {
                Ok(mirror) => mirror,
                Err(error) if !failures.is_empty() => {
                    anyhow::bail!(
                        "could not download {filename}:\n  {} ({}); last error: {error}",
                        failures.join("\n  "),
                        failures.len(),
                    );
                }
                Err(error) => return Err(error),
            };

            tried.push(&mirror.name);

            let path = self.mirrorlist.package_path_for(
                mirror,
                &self.repository,
                &self.architecture,
                filename,
            );

            match client.fetch_bytes(mirror, &path) {
                Ok(data) => {
                    if let Err(error) = verify_bytes(&data, &expected_checksum) {
                        failures.push(format!("{}: {error}", mirror.name));
                        continue;
                    }

                    break data;
                }
                Err(error) => {
                    failures.push(format!("{}: {error}", mirror.name));
                }
            }
        };

        Ok(data)
    }
}

/// Write `data` to `path` atomically, so a concurrent reader (or a
/// crash) never sees a half-written cache entry.
fn write_cache(path: &Path, data: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let temporary = path.with_extension(format!("part-{}", std::process::id()));

    {
        let mut file = std::fs::File::create(&temporary)?;

        file.write_all(data)?;
        file.sync_all()?;
    }

    std::fs::rename(&temporary, path)?;

    Ok(())
}

/// The checksum a package advertises, as an error when it has none.
pub fn checksum_of(package: &Package) -> anyhow::Result<String> {
    package
        .checksum
        .clone()
        .ok_or_else(|| anyhow::anyhow!("package {} has no SHA-256 checksum", package.name))
}

/// Lowercase hex of the SHA-256 of `data`, matching the format used in
/// repository indexes.
pub fn hex_sha256(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);

    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Compare `data` against a lowercase-hex SHA-256, case-insensitively.
pub fn verify_bytes(data: &[u8], expected: &str) -> anyhow::Result<()> {
    let actual = hex_sha256(data);

    if !actual.eq_ignore_ascii_case(expected) {
        anyhow::bail!(
            "package checksum mismatch: expected {}, got {}",
            expected,
            actual
        );
    }

    Ok(())
}

/// Arch package metadata files that must never land in the target root.
fn is_package_metadata(path: &Path) -> bool {
    let file_name = path.file_name().and_then(|name| name.to_str());

    if matches!(
        file_name,
        Some(".PKGINFO") | Some(".INSTALL") | Some(".MTREE") | Some(".BUILDINFO")
    ) {
        return true;
    }

    // `makepkg` also stores the install scriptlet as
    // `<pkgname>-<pkgver>-<pkgrel>.install`; those live at the archive
    // root (`./<name>.install`) and belong in
    // `/var/lib/pacman/local/<pkg>/`. Nested files such as
    // `usr/share/x/hooks.install` are real payload and must survive.
    let normal_components = path
        .components()
        .filter(|component| matches!(component, std::path::Component::Normal(_)))
        .count();

    normal_components == 1 && file_name.is_some_and(|name| name.ends_with(".install"))
}

/// Apply the permission bits stored in the archive entry.
///
/// Package payloads rely on these bits (for example `/usr/bin/*` is
/// 0755 and `/etc/*.conf` is 0644/0600), but the extraction code
/// creates files with the process umask, which silently turns every
/// executable into a non-executable file.
/// Whether two paths hold byte-identical regular files.
///
/// Used to decide whether a stale file may be replaced by a hard link
/// to another one. Sizes are compared first, and the content only when
/// they match, so the common "different file" case costs one `stat`.
fn same_content(left: &Path, right: &Path) -> anyhow::Result<bool> {
    let left_meta = std::fs::metadata(left)?;
    let right_meta = std::fs::metadata(right)?;

    if left_meta.len() != right_meta.len() {
        return Ok(false);
    }

    Ok(std::fs::read(left)? == std::fs::read(right)?)
}

/// `EINVAL`: what `readlink(2)` returns for a path that exists but is
/// not a symlink. Rust's `read_link` surfaces it as an `io::Error` with
/// no `ErrorKind` mapping, so the raw value is what has to be compared.
const EINVAL: i32 = 22;

/// Whether `path` is a directory with no entries.
fn is_empty_directory(path: &Path) -> anyhow::Result<bool> {
    Ok(std::fs::read_dir(path)?.next().is_none())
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

fn extract_package(root: &Root, data: &[u8]) -> anyhow::Result<Extracted> {
    use std::fs;

    let decoder = zstd::stream::read::Decoder::new(Cursor::new(data))?;
    let mut archive = Archive::new(decoder);

    println!("Extracting package into {}", root.path().display());

    let mut hard_links: Vec<(PathBuf, PathBuf)> = Vec::new();

    // Root-relative paths this package created, so installation records
    // can describe exactly what `remove` has to clean up.
    let mut created: Vec<String> = Vec::new();

    let mut checksums: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();

    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();

        validate_archive_path(&path)?;

        // Arch packages carry metadata next to the payload. `.PKGINFO`
        // and the `scriptlet` (`.INSTALL`) file belong in
        // `/var/lib/pacman/local/<pkg>/`, never in the filesystem root.
        if is_package_metadata(&path) {
            continue;
        }

        let destination = root.join(&path);

        // Record every entry that is neither metadata nor one of the
        // deferred hard links (those are recorded when created).
        if entry.header().entry_type() != EntryType::Link {
            created.push(recorded_path(&path));
        }

        match entry.header().entry_type() {
            EntryType::Directory => {
                fs::create_dir_all(&destination)?;

                set_mode(&destination, entry.header().mode()?)?;
            }

            EntryType::Regular => {
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent)?;
                }

                // Extract into a temporary sibling first so the final
                // permissions are applied before the file appears under
                // its real name. Creating it read-write always (instead
                // of via `File::create`) keeps read-only payloads (0444)
                // openable for writing during extraction.
                let temporary = destination.with_extension("systemplumber-part");

                let result = (|| -> anyhow::Result<String> {
                    let mut file = fs::File::create(&temporary)?;

                    // Hash the bytes as they are written, so the record can
                    // later tell an unmodified file from an edited one.
                    let mut hasher = Sha256::new();
                    let mut buffer = [0u8; 64 * 1024];

                    loop {
                        let read = std::io::Read::read(&mut entry, &mut buffer)?;

                        if read == 0 {
                            break;
                        }

                        hasher.update(&buffer[..read]);
                        std::io::Write::write_all(&mut file, &buffer[..read])?;
                    }

                    file.sync_all()?;

                    set_mode(&temporary, entry.header().mode()?)?;

                    fs::rename(&temporary, &destination)?;

                    Ok(digest_hex(&hasher.finalize()))
                })();

                if result.is_err() {
                    let _ = fs::remove_file(&temporary);
                }

                let digest = result.map_err(|error| {
                    anyhow::anyhow!("failed to install {}: {}", destination.display(), error)
                })?;

                checksums.insert(recorded_path(&path), digest);
            }

            EntryType::Symlink => {
                let target = entry
                    .link_name()?
                    .ok_or_else(|| anyhow::anyhow!("symlink {} has no target", path.display()))?;

                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent)?;
                }

                match fs::read_link(&destination) {
                    Ok(existing_target) if existing_target == target => {
                        continue;
                    }
                    Ok(existing_target) => {
                        anyhow::bail!(
                            "symlink conflict at {}: existing target is {}, expected {}",
                            destination.display(),
                            existing_target.display(),
                            target.display()
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}

                    // The path exists but is not a symlink. Two cases
                    // matter, and they are not symmetric:
                    //
                    // * an *empty* directory: the classic merged-/usr
                    //   upgrade, where `/bin` was a directory and the
                    //   package now ships `/bin -> usr/bin`. Replacing it
                    //   is correct, and nothing is lost.
                    // * anything else: a real directory with content, or
                    //   a regular file. Refusing here is what keeps an
                    //   install from deleting a populated `/etc`.
                    Err(error) if error.raw_os_error() == Some(EINVAL) => {
                        let metadata = fs::symlink_metadata(&destination)?;

                        if metadata.is_dir() && is_empty_directory(&destination)? {
                            fs::remove_dir(&destination)?;
                        } else {
                            anyhow::bail!(
                                "cannot replace {} with a symlink to {}: it exists and is not empty \
                                 ({})",
                                destination.display(),
                                target.display(),
                                if metadata.is_dir() {
                                    "directory"
                                } else {
                                    "file"
                                }
                            );
                        }
                    }

                    Err(error) => {
                        return Err(anyhow::anyhow!(
                            "failed to inspect symlink {}: {}",
                            destination.display(),
                            error
                        ));
                    }
                }

                #[cfg(unix)]
                std::os::unix::fs::symlink(&target, &destination).map_err(|error| {
                    anyhow::anyhow!(
                        "failed to create symlink {} -> {}: {}",
                        destination.display(),
                        target.display(),
                        error
                    )
                })?;

                #[cfg(not(unix))]
                anyhow::bail!("symlinks are not supported on this platform");
            }

            EntryType::Link => {
                let target = entry
                    .link_name()?
                    .ok_or_else(|| anyhow::anyhow!("hard link {} has no target", path.display()))?
                    .into_owned();

                validate_archive_path(&target)?;
                hard_links.push((path, target));
            }

            entry_type => {
                println!(
                    "Skipping unsupported archive entry {:?}: {}",
                    entry_type,
                    path.display()
                );
            }
        }
    }

    // Arch tar hard-link targets are archive-root-relative, not
    // relative to the directory containing the destination.
    //
    // Retry pending links so chains of hard links can be resolved.
    while !hard_links.is_empty() {
        let mut unresolved = Vec::new();
        let mut created_any = false;

        for (path, target) in hard_links {
            let destination = root.join(&path);
            let target_path = root.join(&target);

            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }

            let target_metadata = match fs::metadata(&target_path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    unresolved.push((path, target));
                    continue;
                }
                Err(error) => {
                    return Err(anyhow::anyhow!(
                        "failed to inspect hard-link target {}: {}",
                        target_path.display(),
                        error
                    ));
                }
            };

            match fs::symlink_metadata(&destination) {
                Ok(_) => {
                    let destination_metadata = fs::metadata(&destination).map_err(|error| {
                        anyhow::anyhow!(
                            "failed to inspect existing hard-link destination {}: {}",
                            destination.display(),
                            error
                        )
                    })?;

                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;

                        // Already the same inode: nothing to do.
                        if destination_metadata.dev() == target_metadata.dev()
                            && destination_metadata.ino() == target_metadata.ino()
                        {
                            created_any = true;
                            continue;
                        }
                    }

                    // Different inode. That is normal on a reinstall or
                    // an upgrade: the previous version left its own copy
                    // at this path, and the package now links it to
                    // another file. `tzdata` is the classic case - it
                    // ships the real file and then links dozens of zone
                    // names to it.
                    //
                    // Replacing is only safe when the content matches
                    // what the link target now holds; otherwise this is
                    // two genuinely different files and the package
                    // layout is contradictory.
                    if !same_content(&destination, &target_path)? {
                        anyhow::bail!(
                            "hard-link destination exists with different content: {} -> {}",
                            destination.display(),
                            target_path.display()
                        );
                    }

                    fs::remove_file(&destination)?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(anyhow::anyhow!(
                        "failed to inspect hard-link destination {}: {}",
                        destination.display(),
                        error
                    ));
                }
            }

            #[cfg(unix)]
            fs::hard_link(&target_path, &destination).map_err(|error| {
                anyhow::anyhow!(
                    "failed to create hard link {} -> {}: {}",
                    destination.display(),
                    target_path.display(),
                    error
                )
            })?;

            #[cfg(not(unix))]
            anyhow::bail!("hard links are not supported on this platform");

            created.push(recorded_path(&path));

            created_any = true;
        }

        if unresolved.is_empty() {
            break;
        }

        if !created_any {
            let (path, target) = &unresolved[0];
            anyhow::bail!(
                "could not resolve hard link {} -> {}: target was not found after retrying pending links",
                root.join(path).display(),
                root.join(target).display()
            );
        }

        hard_links = unresolved;
    }

    created.sort();
    created.dedup();

    Ok(Extracted {
        files: created,
        checksums,
    })
}

/// Lowercase hex of a digest, matching the format used in repository
/// indexes.
fn digest_hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Normalise an archive path into the root-relative form stored in
/// installation records: `./usr/bin/foo` becomes `/usr/bin/foo`.
fn recorded_path(path: &Path) -> String {
    let cleaned = path
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/");

    format!("/{cleaned}")
}

fn validate_archive_path(path: &Path) -> anyhow::Result<()> {
    if path.is_absolute() {
        anyhow::bail!(
            "refusing to extract absolute archive path: {}
            ",
            path.display()
        );
    }

    for component in path.components() {
        if matches!(component, std::path::Component::ParentDir) {
            anyhow::bail!(
                "refusing to extract unsafe archive path: {}
                ",
                path.display()
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a `.pkg.tar`-shaped archive: entries as `(path, kind)`.
    enum Kind<'a> {
        Dir,
        File(&'a str),
        Symlink(&'a str),
        HardLink(&'a str),
    }

    fn archive(entries: &[(&str, Kind)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());

        for (path, kind) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o755);

            match kind {
                Kind::Dir => {
                    header.set_entry_type(EntryType::Directory);
                    header.set_size(0);
                    header.set_cksum();
                    builder
                        .append_data(&mut header, path, std::io::empty())
                        .unwrap();
                }

                Kind::File(contents) => {
                    header.set_entry_type(EntryType::Regular);
                    header.set_size(contents.len() as u64);
                    header.set_cksum();
                    builder
                        .append_data(&mut header, path, contents.as_bytes())
                        .unwrap();
                }

                Kind::Symlink(target) => {
                    header.set_entry_type(EntryType::Symlink);
                    header.set_size(0);
                    header.set_cksum();
                    builder.append_link(&mut header, path, target).unwrap();
                }

                Kind::HardLink(target) => {
                    header.set_entry_type(EntryType::Link);
                    header.set_size(0);
                    header.set_cksum();
                    builder.append_link(&mut header, path, target).unwrap();
                }
            }
        }

        let tar = builder.into_inner().unwrap();

        // `extract_package` reads zstd-compressed packages, which is what
        // a real `.pkg.tar.zst` is; a bare tar would fail to decompress.
        zstd::stream::encode_all(&tar[..], 3).unwrap()
    }

    fn temp_root() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "systemplumber-arch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        std::fs::create_dir_all(&path).unwrap();

        path
    }

    /// The merged-/usr upgrade: a root where `/bin` is still a real
    /// directory gets `bin -> usr/bin` from `filesystem`. Replacing an
    /// empty directory is correct and must not abort the install.
    #[test]
    fn an_empty_directory_is_replaced_by_the_packages_symlink() {
        let directory = temp_root();
        let root = Root::new(&directory);

        std::fs::create_dir_all(root.join("/bin")).unwrap();
        std::fs::create_dir_all(root.join("/usr/bin")).unwrap();

        let data = archive(&[("usr", Kind::Dir), ("bin", Kind::Symlink("usr/bin"))]);

        extract_package(&root, &data).expect("extraction must succeed");

        let link = std::fs::read_link(root.join("/bin")).unwrap();

        assert_eq!(link, std::path::Path::new("usr/bin"));

        let _ = std::fs::remove_dir_all(&directory);
    }

    /// The dangerous case: a *populated* directory must not be silently
    /// deleted to make room for a symlink. Aborting is the safe answer.
    #[test]
    fn a_populated_directory_is_not_clobbered() {
        let directory = temp_root();
        let root = Root::new(&directory);

        std::fs::create_dir_all(root.join("/bin")).unwrap();
        std::fs::write(root.join("/bin/sh"), b"a real shell").unwrap();

        let data = archive(&[("bin", Kind::Symlink("usr/bin"))]);

        let error = extract_package(&root, &data).unwrap_err().to_string();

        assert!(error.contains("not empty"), "{error}");

        // And the file survived.
        assert_eq!(
            std::fs::read(root.join("/bin/sh")).unwrap(),
            b"a real shell"
        );

        let _ = std::fs::remove_dir_all(&directory);
    }

    /// An existing symlink with the same target is a no-op, so
    /// reinstalling a package is idempotent.
    #[test]
    fn an_identical_symlink_is_left_alone() {
        let directory = temp_root();
        let root = Root::new(&directory);

        std::fs::create_dir_all(root.join("/usr/bin")).unwrap();
        std::os::unix::fs::symlink("usr/bin", root.join("/bin")).unwrap();

        let data = archive(&[("bin", Kind::Symlink("usr/bin"))]);

        extract_package(&root, &data).expect("idempotent");

        assert_eq!(
            std::fs::read_link(root.join("/bin")).unwrap(),
            std::path::Path::new("usr/bin")
        );

        let _ = std::fs::remove_dir_all(&directory);
    }

    /// A symlink pointing somewhere else is a genuine conflict.
    #[test]
    fn a_different_symlink_target_is_a_conflict() {
        let directory = temp_root();
        let root = Root::new(&directory);

        std::fs::create_dir_all(root.join("/usr/bin")).unwrap();
        std::os::unix::fs::symlink("/elsewhere", root.join("/bin")).unwrap();

        let data = archive(&[("bin", Kind::Symlink("usr/bin"))]);

        let error = extract_package(&root, &data).unwrap_err().to_string();

        assert!(error.contains("symlink conflict"), "{error}");

        let _ = std::fs::remove_dir_all(&directory);
    }

    /// `tzdata` ships a real file and then links dozens of names to it.
    /// On a reinstall the destination already exists as its own inode
    /// with identical content, and that must succeed - it aborted a real
    /// Arch bootstrap before this was handled.
    #[test]
    fn a_hard_link_replaces_an_identical_existing_file() {
        let directory = temp_root();
        let root = Root::new(&directory);

        std::fs::create_dir_all(root.join("/zone/Africa")).unwrap();

        // A pre-existing copy, as an earlier version would have left it.
        std::fs::write(root.join("/zone/Africa/Abidjan"), b"zone-data").unwrap();
        std::fs::write(root.join("/zone/Africa/Accra"), b"zone-data").unwrap();

        let data = archive(&[("zone/Africa/Accra", Kind::HardLink("zone/Africa/Abidjan"))]);

        extract_package(&root, &data).expect("an identical stale file may be relinked");

        // Now it really is a hard link to the target.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            let link = std::fs::metadata(root.join("/zone/Africa/Accra")).unwrap();
            let target = std::fs::metadata(root.join("/zone/Africa/Abidjan")).unwrap();

            assert_eq!(link.ino(), target.ino(), "not a hard link after extraction");
        }

        let _ = std::fs::remove_dir_all(&directory);
    }

    /// Two different files with the same name are a contradiction in the
    /// package, and must be refused rather than silently resolved.
    #[test]
    fn a_hard_link_over_different_content_is_refused() {
        let directory = temp_root();
        let root = Root::new(&directory);

        std::fs::create_dir_all(root.join("/zone/Africa")).unwrap();

        std::fs::write(root.join("/zone/Africa/Abidjan"), b"zone-data").unwrap();
        std::fs::write(root.join("/zone/Africa/Accra"), b"other-data").unwrap();

        let data = archive(&[("zone/Africa/Accra", Kind::HardLink("zone/Africa/Abidjan"))]);

        let error = extract_package(&root, &data).unwrap_err().to_string();

        assert!(error.contains("different content"), "{error}");

        // The existing file is untouched.
        assert_eq!(
            std::fs::read(root.join("/zone/Africa/Accra")).unwrap(),
            b"other-data"
        );

        let _ = std::fs::remove_dir_all(&directory);
    }
}

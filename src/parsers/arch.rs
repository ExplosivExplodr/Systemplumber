use std::io::{BufRead, BufReader, Read};

use tar::Archive;

use crate::package::Package;

pub fn parse_desc(reader: impl Read) -> anyhow::Result<Package> {
    let reader = BufReader::new(reader);

    let mut name = None;
    let mut version = None;
    let mut architecture = None;
    let mut description = None;
    let mut dependencies = Vec::new();
    let mut filename = None;
    let mut provides = Vec::new();
    let mut checksum = None;
    let mut section = String::new();

    for line in reader.lines() {
        let line = line?;

        if line.is_empty() {
            continue;
        }

        if line.starts_with('%') && line.ends_with('%') {
            section = line;
            continue;
        }

        match section.as_str() {
            "%NAME%" => name = Some(line),
            "%VERSION%" => version = Some(line),
            "%ARCH%" => architecture = Some(line),
            "%DESC%" => description = Some(line),
            "%PROVIDES%" => provides.push(line),

            "%FILENAME%" => {
                filename = Some(line);
            }

            "%SHA256SUM%" => {
                checksum = Some(line);
            }

            "%DEPENDS%" => {
                dependencies.push(line);
            }

            _ => {}
        }
    }

    Ok(Package {
        name: name.ok_or_else(|| anyhow::anyhow!("missing %NAME%"))?,
        version: version.ok_or_else(|| anyhow::anyhow!("missing %VERSION%"))?,
        architecture: architecture.ok_or_else(|| anyhow::anyhow!("missing %ARCH%"))?,
        description: description.unwrap_or_default(),
        dependencies,
        repository: None,
        filename,
        provides,
        checksum,
    })
}

/// Collect `desc` and `depends` files from one repository archive.
///
/// Arch's official repositories put every field in a single `desc` file.
/// Arch Linux ARM splits the dependency metadata into a sibling
/// `depends` file, so a parser that only reads `desc` silently drops
/// every dependency (and every `provides` capability).
fn parse_tar<R: Read>(reader: R) -> anyhow::Result<Vec<Package>> {
    let mut archive = Archive::new(reader);

    // Keyed by the package directory, e.g. `acl-2.4.0-1`.
    let mut descs: Vec<(String, Package)> = Vec::new();
    let mut depends: std::collections::HashMap<String, ExtraMetadata> =
        std::collections::HashMap::new();

    for entry in archive.entries()? {
        let mut entry = entry?;

        let path = entry.path()?.into_owned();

        let file_name = match path.file_name().and_then(|name| name.to_str()) {
            Some(name) => name.to_string(),
            None => continue,
        };

        let directory = path
            .parent()
            .and_then(|parent| parent.file_name())
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();

        match file_name.as_str() {
            "desc" => {
                let mut package = parse_desc(&mut entry)?;

                // `desc` may already carry these fields (Arch official).
                let extra = ExtraMetadata {
                    dependencies: package.dependencies.clone(),
                    provides: package.provides.clone(),
                };

                package.dependencies.clear();
                package.provides.clear();

                descs.push((directory.clone(), package));

                depends
                    .entry(directory)
                    .and_modify(|existing| {
                        existing.dependencies.extend(extra.dependencies.clone());
                        existing.provides.extend(extra.provides.clone());
                    })
                    .or_insert(extra);
            }
            "depends" => {
                let mut text = String::new();
                entry.read_to_string(&mut text)?;

                let extra = ExtraMetadata::parse(&text);

                depends
                    .entry(directory)
                    .and_modify(|existing| {
                        existing.dependencies.extend(extra.dependencies.clone());
                        existing.provides.extend(extra.provides.clone());
                    })
                    .or_insert(extra);
            }
            _ => {}
        }
    }

    let mut packages = Vec::with_capacity(descs.len());

    for (directory, mut package) in descs {
        if let Some(extra) = depends.remove(&directory) {
            package.dependencies.extend(extra.dependencies);
            package.provides.extend(extra.provides);
        }

        package.dependencies.sort();
        package.dependencies.dedup();
        package.provides.sort();
        package.provides.dedup();

        packages.push(package);
    }

    Ok(packages)
}

/// The optional `depends` half of a repository entry.
#[derive(Debug, Default)]
struct ExtraMetadata {
    dependencies: Vec<String>,
    provides: Vec<String>,
}

impl ExtraMetadata {
    fn parse(contents: &str) -> Self {
        let mut extra = Self::default();
        let mut section = String::new();

        for line in contents.lines() {
            let line = line.trim_end();

            if line.is_empty() {
                continue;
            }

            if line.starts_with('%') && line.ends_with('%') {
                section = line.to_string();
                continue;
            }

            match section.as_str() {
                "%DEPENDS%" => extra.dependencies.push(line.to_string()),
                "%PROVIDES%" => extra.provides.push(line.to_string()),
                _ => {}
            }
        }

        extra
    }
}

pub fn parse_repository<R: Read>(mut reader: R) -> anyhow::Result<Vec<Package>> {
    use flate2::read::GzDecoder;

    let mut data = Vec::new();
    reader.read_to_end(&mut data)?;

    // Zstandard
    if data.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        let decoder = zstd::stream::read::Decoder::new(&data[..])?;
        return parse_tar(decoder);
    }

    // Gzip
    if data.starts_with(&[0x1F, 0x8B]) {
        let decoder = GzDecoder::new(&data[..]);
        return parse_tar(decoder);
    }

    // Uncompressed tar
    parse_tar(&data[..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Build a repository index in the given style.
    fn index(split: bool) -> Vec<u8> {
        let desc = if split {
            // Arch Linux ARM: dependency metadata lives in `depends`.
            "%FILENAME%\nacl-2.4.0-1-aarch64.pkg.tar.xz\n\n%NAME%\nacl\n\n%VERSION%\n2.4.0-1\n\n%DESC%\nAccess control list utilities\n\n%ARCH%\naarch64\n\n%SHA256SUM%\nabc123\n"
        } else {
            // Arch official: everything in `desc`.
            "%FILENAME%\nacl-2.4.0-1-x86_64.pkg.tar.zst\n\n%NAME%\nacl\n\n%VERSION%\n2.4.0-1\n\n%DESC%\nAccess control list utilities\n\n%ARCH%\nx86_64\n\n%SHA256SUM%\nabc123\n\n%DEPENDS%\nglibc\n\n%PROVIDES%\nlibacl.so=1-64\n"
        };

        let depends = "%DEPENDS%\nglibc\n\n%PROVIDES%\nlibacl.so=1-64\n";

        let mut builder = tar::Builder::new(Vec::new());

        let mut add = |name: &str, contents: &str| {
            let data = contents.as_bytes();
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, name, Cursor::new(data))
                .unwrap();
        };

        add("acl-2.4.0-1/desc", desc);

        if split {
            add("acl-2.4.0-1/depends", depends);
        }

        builder.into_inner().unwrap()
    }

    #[test]
    fn arch_official_style_reads_everything_from_desc() {
        let packages = parse_tar(Cursor::new(index(false))).unwrap();

        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].name, "acl");
        assert_eq!(packages[0].dependencies, ["glibc"]);
        assert_eq!(packages[0].provides, ["libacl.so=1-64"]);
    }

    /// Regression: Arch Linux ARM splits `%DEPENDS%`/`%PROVIDES%` into a
    /// sibling `depends` file. Reading only `desc` silently produced
    /// packages with no dependencies at all, so a sync of the real ALARM
    /// repository yielded 0/314 packages with deps instead of 280/314.
    #[test]
    fn alarm_style_merges_the_separate_depends_file() {
        let packages = parse_tar(Cursor::new(index(true))).unwrap();

        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].name, "acl");
        assert_eq!(
            packages[0].dependencies,
            ["glibc"],
            "dependencies must come from the sibling depends file"
        );
        assert_eq!(packages[0].provides, ["libacl.so=1-64"]);
        assert_eq!(packages[0].architecture, "aarch64");
    }

    #[test]
    fn duplicate_fields_are_not_doubled_when_both_files_agree() {
        // A repository that repeats fields in both files must not end up
        // with the dependency listed twice.
        let mut data = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut data);

            for (name, contents) in [
                (
                    "p-1/desc",
                    "%NAME%\np\n\n%VERSION%\n1\n\n%ARCH%\nany\n\n%DEPENDS%\nglibc\n",
                ),
                ("p-1/depends", "%DEPENDS%\nglibc\n"),
            ] {
                let bytes = contents.as_bytes();
                let mut header = tar::Header::new_gnu();
                header.set_size(bytes.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder
                    .append_data(&mut header, name, Cursor::new(bytes))
                    .unwrap();
            }
        }

        let packages = parse_tar(Cursor::new(data)).unwrap();

        assert_eq!(packages[0].dependencies, ["glibc"]);
    }
}

//! Debian index format (`Packages` / `Packages.gz`).
//!
//! Proves the parser seam: the catalog, resolver, installer and the rest
//! of `flush` only ever see [`Package`], so a second distribution format
//! is a parser, not a fork.
//!
//! Differences that matter for this mapping:
//!
//! * Debian dependencies are `Depends` with `(>= 1.2)` constraints in
//!   parentheses, alternatives with `|`, and architecture qualifiers.
//!   `flush`'s resolver understands `name`, `name>=version` and
//!   `name=version`, so alternatives keep their first choice and version
//!   constraints are rewritten into that form.
//! * `Filename` is relative to the mirror root, which the generic layout's
//!   `package_template = "{filename}"` expresses.
//! * `SHA256` maps onto the same checksum field Arch indexes use.

use std::io::Read;

use crate::package::Package;

/// Parse an uncompressed or gzip-compressed `Packages` index.
pub fn parse_repository<R: Read>(mut reader: R) -> anyhow::Result<Vec<Package>> {
    use flate2::read::GzDecoder;

    let mut data = Vec::new();
    reader.read_to_end(&mut data)?;

    // Gzip
    if data.starts_with(&[0x1F, 0x8B]) {
        let mut text = String::new();
        GzDecoder::new(&data[..]).read_to_string(&mut text)?;

        return Ok(parse_text(&text));
    }

    // Uncompressed (or something the UTF-8 conversion will reject loudly).
    let text = String::from_utf8(data)
        .map_err(|_| anyhow::anyhow!("Packages index is neither gzip nor UTF-8 text"))?;

    Ok(parse_text(&text))
}

/// Parse the RFC822-style stanzas of a `Packages` file.
pub fn parse_text(text: &str) -> Vec<Package> {
    let mut packages = Vec::new();
    let mut stanza: Vec<(&str, String)> = Vec::new();

    // The format ends a stanza with an empty line; the last one may omit
    // it, so flush whatever is pending at the end too.
    for line in text.lines().chain(std::iter::once("")) {
        if line.trim().is_empty() {
            if let Some(package) = build(&stanza) {
                packages.push(package);
            }

            stanza.clear();
            continue;
        }

        // Continuation lines (Description with a long body) start with a
        // space or tab and belong to the previous field.
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some((_, value)) = stanza.last_mut() {
                value.push('\n');
                value.push_str(line.trim());
            }

            continue;
        }

        if let Some((key, value)) = line.split_once(':') {
            stanza.push((key.trim(), value.trim().to_string()));
        }
    }

    packages
}

fn build(stanza: &[(&str, String)]) -> Option<Package> {
    let field = |name: &str| {
        stanza
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    };

    let name = field("Package")?.to_string();
    let version = field("Version").unwrap_or("0").to_string();

    let dependencies = field("Depends").map(parse_depends).unwrap_or_default();

    let provides = field("Provides")
        .map(|value| {
            split_list(value)
                .into_iter()
                .map(|alternative| rewrite_constraint(alternative.split('|').next().unwrap_or("")))
                .filter(|name| !name.is_empty())
                .collect()
        })
        .unwrap_or_default();

    Some(Package {
        name,
        version,
        architecture: field("Architecture").unwrap_or("all").to_string(),
        description: field("Description")
            .unwrap_or_default()
            .lines()
            .next()
            .unwrap_or_default()
            .to_string(),
        dependencies,
        repository: None,
        // Relative to the mirror root; see the module docs.
        filename: field("Filename").map(str::to_string),
        checksum: field("SHA256").map(str::to_string),
        provides,
    })
}

/// `libc6 (>= 2.34), libgcc-s1 | libgcc1` becomes
/// `["libc6>=2.34", "libgcc-s1"]`.
fn parse_depends(value: &str) -> Vec<String> {
    split_list(value)
        .into_iter()
        // Alternatives are resolved to the first choice: the resolver
        // picks one provider per capability anyway, and `foo | bar` is
        // not an expression it understands.
        .map(|alternative| rewrite_constraint(alternative.split('|').next().unwrap_or("")))
        .filter(|alternative| !alternative.is_empty())
        .collect()
}

/// `libc6 (>= 2.34)` -> `libc6>=2.34`; `foo:any` -> `foo`.
fn rewrite_constraint(expression: &str) -> String {
    let expression = expression.trim();

    let (name, rest) = match expression.find('(') {
        Some(open) => (&expression[..open], Some(&expression[open..])),
        None => (expression, None),
    };

    // Architecture qualifiers (`foo:any`, `foo:amd64`) are not part of the
    // package name.
    let name = match name.find(':') {
        Some(index) => &name[..index],
        None => name,
    };

    let name = name.trim();

    match rest.and_then(|rest| {
        let start = rest.find('(')?;
        let end = rest.find(')')?;
        (end > start).then(|| rest[start + 1..end].trim())
    }) {
        Some(constraint) => {
            // `>= 1.2` -> `>=1.2`; `<< 2` and `>> 1` have no Arch
            // equivalent, so keep the closest form.
            let constraint = constraint
                .replace("<<", "<")
                .replace(">>", ">")
                .replace(' ', "");

            format!("{name}{constraint}")
        }
        None => name.to_string(),
    }
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKAGES: &str = "\
Package: hello
Version: 2.10-3
Architecture: amd64
Depends: libc6 (>= 2.34), libgcc-s1 | libgcc1
SHA256: 1234abcd
Description: friendly greeter
 Prints a nice greeting.
Filename: pool/main/h/hello/hello_2.10-3_amd64.deb

Package: libc6
Version: 2.36-9+deb12u4
Architecture: amd64
Provides: libc6 (= 2.36), glibc
Description: GNU C Library
Filename: pool/main/g/glibc/libc6_2.36-9+deb12u4_amd64.deb
";

    #[test]
    fn reads_every_stanza() {
        let packages = parse_text(PACKAGES);

        assert_eq!(packages.len(), 2);
        assert_eq!(packages[0].name, "hello");
        assert_eq!(packages[0].version, "2.10-3");
        assert_eq!(packages[0].architecture, "amd64");
        assert_eq!(packages[0].checksum.as_deref(), Some("1234abcd"));
        assert_eq!(
            packages[0].filename.as_deref(),
            Some("pool/main/h/hello/hello_2.10-3_amd64.deb")
        );
        // Continuation lines fold into the description, and only its
        // first line is used as the short description.
        assert_eq!(packages[0].description, "friendly greeter");
    }

    /// The resolver speaks `name>=version`; Debian writes
    /// `name (>= version)` and offers alternatives with `|`.
    #[test]
    fn dependencies_are_rewritten_into_the_resolver_syntax() {
        let packages = parse_text(PACKAGES);

        assert_eq!(packages[0].dependencies, ["libc6>=2.34", "libgcc-s1"]);
    }

    #[test]
    fn provides_keep_only_the_capability_names() {
        let packages = parse_text(PACKAGES);

        assert_eq!(packages[1].provides, ["libc6=2.36", "glibc"]);
    }

    #[test]
    fn gzip_indexes_are_accepted() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(PACKAGES.as_bytes()).unwrap();

        let packages = parse_repository(&encoder.finish().unwrap()[..]).unwrap();

        assert_eq!(packages.len(), 2);
    }

    #[test]
    fn architecture_qualifiers_are_dropped() {
        assert_eq!(
            rewrite_constraint("zlib1g:amd64 (>= 1:1.2)"),
            "zlib1g>=1:1.2"
        );
    }
}

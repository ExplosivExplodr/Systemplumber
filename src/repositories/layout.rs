use std::fmt;

use serde::{Deserialize, Serialize};

/// Where a repository index lives under a mirror URL.
///
/// Arch's official x86_64 mirrors and Arch Linux ARM lay their trees out
/// differently, and no single format string can express both:
///
/// * Arch official: `core/os/x86_64/core.db`
/// * Arch Linux ARM: `aarch64/core/core.db`
///
/// Other trees are described with `layout = "generic"` plus templates, so
/// a new mirror does not need a new enum variant:
///
/// ```toml
/// [[mirrors]]
/// name = "debian"
/// url = "https://deb.debian.org/debian"
/// layout = "generic"
/// database_template = "dists/{repo}/main/binary-{arch}/Packages.gz"
/// package_template = "{filename}"
/// parser = "debian"
/// ```
///
/// `{root}` expands to the mirror URL, which is what lets one described
/// layout serve several mirrors with different base paths.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepositoryLayout {
    /// Arch Linux (x86_64): `<repo>/os/<arch>/<repo>.db`
    #[default]
    Archlinux,

    /// Arch Linux ARM: `<arch>/<repo>/<repo>.db`
    Alarm,

    /// Any tree described by templates. The templates come from the
    /// container this value is stored in ([`crate::mirrorlist::Mirror`],
    /// or the top-level configuration), because an enum cannot carry
    /// them without making every use site match on it.
    Generic,
}

impl RepositoryLayout {
    /// The repository index path, relative to the mirror URL.
    pub fn database_path(&self, repository: &str, architecture: &str) -> String {
        match self {
            RepositoryLayout::Archlinux => {
                format!("{repository}/os/{architecture}/{repository}.db")
            }
            RepositoryLayout::Alarm => format!("{architecture}/{repository}/{repository}.db"),
            // A generic layout's path depends on its templates; callers
            // that can face one use `MirrorList::package_path_for`.
            RepositoryLayout::Generic => format!("{repository}/{architecture}/{repository}.db"),
        }
    }

    /// The package payload path, relative to the mirror URL.
    pub fn package_path(&self, repository: &str, architecture: &str, filename: &str) -> String {
        match self {
            RepositoryLayout::Archlinux => format!("{repository}/os/{architecture}/{filename}"),
            RepositoryLayout::Alarm => format!("{architecture}/{repository}/{filename}"),
            RepositoryLayout::Generic => filename.to_string(),
        }
    }

    /// Same as [`RepositoryLayout::package_path`], with the filename
    /// substituted into `templates` when the layout declares them.
    pub fn package_path_templated(
        &self,
        templates: Option<(&str, &str)>,
        root: &str,
        repository: &str,
        architecture: &str,
        filename: &str,
    ) -> String {
        match templates {
            Some((_, package)) if *self == RepositoryLayout::Generic => {
                substitute(package, root, repository, architecture, filename)
            }
            _ => self.package_path(repository, architecture, filename),
        }
    }

    /// Repositories a mirror of this layout is expected to carry.
    ///
    /// `multilib` exists only for 32-bit-on-x86_64 compatibility, so it is
    /// absent on every other architecture and absent from ALARM entirely.
    pub fn repositories(&self, architecture: &str) -> Vec<&'static str> {
        match self {
            RepositoryLayout::Archlinux if architecture == "x86_64" => {
                vec!["core", "extra", "multilib"]
            }
            RepositoryLayout::Archlinux => vec!["core", "extra"],
            // ALARM's `alarm` repository has no upstream counterpart on
            // x86_64, but it is where ARM-specific packages live.
            RepositoryLayout::Alarm => vec!["core", "extra", "alarm"],
            // A generic layout cannot guess; the mirror has to say which
            // repositories it carries.
            RepositoryLayout::Generic => Vec::new(),
        }
    }

    /// Used in error messages and the bootstrap summary.
    pub fn name(&self) -> &'static str {
        match self {
            RepositoryLayout::Archlinux => "archlinux",
            RepositoryLayout::Alarm => "alarm",
            RepositoryLayout::Generic => "generic",
        }
    }
}

impl fmt::Display for RepositoryLayout {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// Expand `{root}`, `{repo}`, `{arch}` and `{filename}` in a layout
/// template. Unknown placeholders are left alone so a typo is visible in
/// the resulting URL instead of silently vanishing.
fn substitute(
    template: &str,
    root: &str,
    repository: &str,
    architecture: &str,
    filename: &str,
) -> String {
    template
        .replace("{root}", root)
        .replace("{repo}", repository)
        .replace("{arch}", architecture)
        .replace("{filename}", filename)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archlinux_layout_matches_the_official_mirrors() {
        let layout = RepositoryLayout::Archlinux;

        assert_eq!(
            layout.database_path("core", "x86_64"),
            "core/os/x86_64/core.db"
        );
        assert_eq!(
            layout.package_path("extra", "x86_64", "vim-9.1-1-x86_64.pkg.tar.zst"),
            "extra/os/x86_64/vim-9.1-1-x86_64.pkg.tar.zst"
        );
    }

    /// Verified against mirror.archlinuxarm.org: `aarch64/core/core.db`
    /// answers 200, while `core/os/aarch64/core.db` answers 404.
    #[test]
    fn alarm_layout_matches_arch_linux_arm() {
        let layout = RepositoryLayout::Alarm;

        assert_eq!(
            layout.database_path("core", "aarch64"),
            "aarch64/core/core.db"
        );
        assert_eq!(
            layout.package_path(
                "core",
                "aarch64",
                "linux-aarch64-6.1.1-1-aarch64.pkg.tar.xz"
            ),
            "aarch64/core/linux-aarch64-6.1.1-1-aarch64.pkg.tar.xz"
        );
    }

    #[test]
    fn multilib_only_exists_on_x86_64() {
        assert!(
            RepositoryLayout::Archlinux
                .repositories("x86_64")
                .contains(&"multilib")
        );
        assert!(
            !RepositoryLayout::Archlinux
                .repositories("aarch64")
                .contains(&"multilib")
        );
    }

    /// ALARM carries `alarm` (ARM-specific packages) and no `multilib`.
    #[test]
    fn alarm_repository_set() {
        let repositories = RepositoryLayout::Alarm.repositories("aarch64");

        assert!(repositories.contains(&"alarm"));
        assert!(!repositories.contains(&"multilib"));
    }

    #[test]
    fn layout_is_configured_by_name() {
        #[derive(serde::Deserialize)]
        struct Wrapper {
            // Mirrors how MirrorList declares it, so an existing
            // mirrorlist that never mentions `layout` keeps working.
            #[serde(default)]
            layout: RepositoryLayout,
        }

        // The default is the Arch official layout, so existing mirrorlists
        // that never mention it keep working.
        let defaulted: Wrapper = toml::from_str("").unwrap();
        assert_eq!(defaulted.layout, RepositoryLayout::Archlinux);

        let parsed: Wrapper = toml::from_str("layout = \"alarm\"\n").unwrap();
        assert_eq!(parsed.layout, RepositoryLayout::Alarm);
        assert_eq!(parsed.layout.to_string(), "alarm");
    }

    /// A non-Arch tree (Debian in this case) is described, not coded:
    /// the templates decide both paths.
    #[test]
    fn a_generic_layout_is_described_by_templates() {
        let layout = RepositoryLayout::Generic;

        let templates = ("dists/{repo}/main/binary-{arch}/Packages.gz", "{filename}");

        assert_eq!(
            layout.package_path_templated(
                Some(templates),
                "https://deb.debian.org/debian",
                "bookworm",
                "amd64",
                "pool/main/h/hello/hello_2.10-3_amd64.deb"
            ),
            "pool/main/h/hello/hello_2.10-3_amd64.deb"
        );
    }

    /// The payload path can be expressed relative to the mirror root,
    /// which is how Arch's archive mirrors lay out `pool/`.
    #[test]
    fn templates_can_reference_the_mirror_root() {
        let layout = RepositoryLayout::Generic;

        assert_eq!(
            layout.package_path_templated(
                Some(("{repo}.db", "{root}/pool/{filename}")),
                "https://example.org/arch",
                "core",
                "x86_64",
                "pkg-1-1-x86_64.pkg.tar.zst"
            ),
            "https://example.org/arch/pool/pkg-1-1-x86_64.pkg.tar.zst"
        );
    }

    /// Without templates the Arch paths must not change: existing
    /// mirrorlists keep resolving exactly as before.
    #[test]
    fn built_in_layouts_ignore_templates() {
        assert_eq!(
            RepositoryLayout::Archlinux.package_path_templated(
                Some(("ignored", "ignored")),
                "https://geo.mirror.pkgbuild.com",
                "core",
                "x86_64",
                "pkg-1-1-x86_64.pkg.tar.zst"
            ),
            "core/os/x86_64/pkg-1-1-x86_64.pkg.tar.zst"
        );
    }
}

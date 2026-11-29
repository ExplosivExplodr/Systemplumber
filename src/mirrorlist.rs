use serde::{Deserialize, Serialize};

use crate::repositories::layout::RepositoryLayout;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MirrorPreference {
    #[default]
    Fastest,
    Order,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mirror {
    pub name: String,
    pub url: String,

    /// Per-mirror layout override.
    ///
    /// A mirrorlist can mix an archlinux.org mirror with a local ALARM
    /// copy; the global `layout` cannot be right for both, so a mirror may
    /// state its own.
    #[serde(default)]
    pub layout: Option<RepositoryLayout>,

    /// Repositories this mirror carries, when it does not carry all of
    /// the ones the layout implies (a partial or local mirror).
    #[serde(default)]
    pub repositories: Option<Vec<String>>,

    /// Target architecture this mirror is indexed for.
    ///
    /// A mixed mirrorlist (archlinux.org for x86_64 next to a Debian
    /// mirror for amd64) needs this: the path template substitutes the
    /// *mirror's* architecture, not the system's.
    #[serde(default)]
    pub architecture: Option<String>,

    /// `layout = "generic"` templates: repository index and package
    /// payload paths, with `{root}`, `{repo}`, `{arch}` and `{filename}`.
    #[serde(default)]
    pub database_template: Option<String>,

    #[serde(default)]
    pub package_template: Option<String>,

    /// Which index format this mirror serves (`arch`, `debian`). Defaults
    /// to the top-level `parser`, then to `arch`.
    #[serde(default)]
    pub parser: Option<String>,
}

impl Mirror {
    pub fn layout(&self, fallback: RepositoryLayout) -> RepositoryLayout {
        self.layout.unwrap_or(fallback)
    }

    /// Whether this mirror is expected to serve `repository`.
    ///
    /// Without an explicit `repositories` list a mirror is assumed to
    /// carry whatever its layout implies for the target architecture.
    pub fn serves(&self, repository: &str, layout: RepositoryLayout, architecture: &str) -> bool {
        match &self.repositories {
            Some(list) => list.iter().any(|name| name == repository),
            None => layout.repositories(architecture).contains(&repository),
        }
    }

    /// The index format this mirror needs, given the configuration-wide
    /// default.
    pub fn parser<'a>(&'a self, fallback: &'a str) -> &'a str {
        self.parser.as_deref().unwrap_or(fallback)
    }

    /// This mirror's own architecture, or the requested one.
    pub fn architecture<'a>(&'a self, fallback: &'a str) -> &'a str {
        self.architecture.as_deref().unwrap_or(fallback)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirrorList {
    #[serde(default)]
    pub prefer: MirrorPreference,

    #[serde(default = "default_timeout")]
    pub timeout: u64,

    #[serde(default = "default_retries")]
    pub retries: u32,

    /// How repository paths are laid out under each mirror URL.
    ///
    /// Defaults to the Arch official layout, so mirrorlists written
    /// before this key existed keep working.
    #[serde(default)]
    pub layout: RepositoryLayout,

    /// Top-level `layout = "generic"` templates, used by mirrors that do
    /// not declare their own.
    #[serde(default)]
    pub database_template: Option<String>,

    #[serde(default)]
    pub package_template: Option<String>,

    /// Index format for mirrors that do not declare one: `arch` (the
    /// `.db` tar + `desc` files) or `debian` (`Packages`/`Packages.gz`).
    #[serde(default = "default_parser")]
    pub parser: String,

    /// Target architecture to sync and install for.
    ///
    /// Lives here (not only in `bootstrap.toml`) because it determines
    /// which repository paths are fetched, so it must sit next to the
    /// mirrors. `bootstrap.toml`'s `[system] architecture` still wins when
    /// both are present, so an existing configuration keeps working.
    #[serde(default)]
    pub architecture: Option<String>,

    pub mirrors: Vec<Mirror>,
}

fn default_timeout() -> u64 {
    10
}

fn default_retries() -> u32 {
    3
}

fn default_parser() -> String {
    "arch".to_string()
}

impl MirrorList {
    /// Load from an explicit path.
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let contents = std::fs::read_to_string(path)?;
        let mirrors: Self = toml::from_str(&contents)?;

        mirrors.validate()?;

        Ok(mirrors)
    }

    /// Load the configuration for a root.
    ///
    /// `systemplumber.toml` is the general package-manager configuration
    /// (mirrors, layout, target architecture). `mirrorlist.toml` is still
    /// read when no general config exists, so existing roots keep working
    /// without a migration step.
    pub fn load_for(root: &crate::root::Root) -> anyhow::Result<Self> {
        let primary = root.config();
        let legacy = root.mirrorlist();

        if primary.exists() {
            return Self::load(&primary);
        }

        if legacy.exists() {
            return Self::load(&legacy);
        }

        anyhow::bail!(
            "no package manager configuration found; create {} with at least one [[mirrors]] entry",
            primary.display()
        )
    }

    /// Target architecture, or `None` when unspecified.
    pub fn architecture(&self) -> Option<&str> {
        self.architecture.as_deref()
    }

    /// This mirror's `(database, package)` templates, preferring its own
    /// over the configuration-wide ones.
    fn templates<'a>(&'a self, mirror: &'a Mirror) -> Option<(&'a str, &'a str)> {
        match (&mirror.database_template, &mirror.package_template) {
            (Some(database), Some(package)) => Some((database.as_str(), package.as_str())),
            (Some(database), None) => Some((database.as_str(), self.package_template.as_deref()?)),
            (None, Some(package)) => Some((self.database_template.as_deref()?, package.as_str())),
            (None, None) => self
                .database_template
                .as_deref()
                .zip(self.package_template.as_deref()),
        }
    }

    /// The repository index path on `mirror`, relative to its URL.
    pub fn database_path_for(
        &self,
        mirror: &Mirror,
        repository: &str,
        architecture: &str,
    ) -> String {
        let layout = mirror.layout(self.layout);
        let architecture = mirror.architecture(architecture);

        match self.templates(mirror) {
            Some((database, _)) if layout == RepositoryLayout::Generic => database
                .replace("{root}", &mirror.url)
                .replace("{repo}", repository)
                .replace("{arch}", architecture),

            _ => layout.database_path(repository, architecture),
        }
    }

    /// The package payload path on `mirror`, relative to its URL.
    pub fn package_path_for(
        &self,
        mirror: &Mirror,
        repository: &str,
        architecture: &str,
        filename: &str,
    ) -> String {
        let layout = mirror.layout(self.layout);
        let architecture = mirror.architecture(architecture);

        layout.package_path_templated(
            self.templates(mirror),
            &mirror.url,
            repository,
            architecture,
            filename,
        )
    }

    /// Whether any mirror says it carries `repository`.
    ///
    /// Sync uses this so a mirrorlist describing two systems (say Arch on
    /// x86_64 and Debian on amd64) only syncs the repositories that are
    /// actually served, instead of treating the missing ones as failures.
    pub fn carries_any(&self, repository: &str, architecture: &str) -> bool {
        self.mirrors.iter().any(|mirror| {
            let layout = mirror.layout(self.layout);
            let repository_served = match (&mirror.repositories, layout) {
                (Some(list), _) => list.iter().any(|name| name == repository),
                (None, RepositoryLayout::Generic) => {
                    // A generic mirror cannot enumerate; assume it serves
                    // what the user asked for.
                    true
                }
                (None, layout) => layout.repositories(architecture).contains(&repository),
            };

            repository_served
        })
    }

    /// Every repository name mentioned by any mirror, for generic layouts
    /// where the list cannot be inferred from the layout.
    pub fn declared_repositories(&self) -> Vec<String> {
        let mut declared: Vec<String> = self
            .mirrors
            .iter()
            .filter_map(|mirror| mirror.repositories.as_ref())
            .flatten()
            .cloned()
            .collect();

        declared.sort();
        declared.dedup();

        declared
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.mirrors.is_empty() {
            anyhow::bail!("configuration contains no mirrors");
        }

        if self.timeout == 0 {
            anyhow::bail!("mirror timeout must be greater than zero");
        }

        if let Some(architecture) = &self.architecture
            && !crate::bootstrap::is_architecture_name(architecture)
        {
            anyhow::bail!(
                "architecture '{architecture}' does not look like a package architecture \
                 (lower-case, e.g. x86_64, aarch64, amd64)"
            );
        }

        for mirror in &self.mirrors {
            if mirror.name.is_empty() {
                anyhow::bail!("mirror name cannot be empty");
            }

            if mirror.url.is_empty() {
                anyhow::bail!("mirror URL cannot be empty");
            }

            if let Some(repositories) = &mirror.repositories
                && repositories.is_empty()
            {
                anyhow::bail!("mirror {} lists no repositories", mirror.name);
            }

            // A generic layout is meaningless without its templates: the
            // paths would be guesses, and every fetch would 404.
            let layout = mirror.layout(self.layout);

            if layout == RepositoryLayout::Generic
                && (mirror.database_template.is_none() && self.database_template.is_none())
            {
                anyhow::bail!(
                    "mirror {} uses layout \"generic\" but declares no database_template",
                    mirror.name
                );
            }

            if layout == RepositoryLayout::Generic
                && (mirror.package_template.is_none() && self.package_template.is_none())
            {
                anyhow::bail!(
                    "mirror {} uses layout \"generic\" but declares no package_template",
                    mirror.name
                );
            }
        }

        match self.parser.as_str() {
            "arch" | "debian" => {}
            other => anyhow::bail!("unknown parser '{other}'; expected one of arch, debian"),
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml_text: &str) -> anyhow::Result<MirrorList> {
        let list: MirrorList = toml::from_str(toml_text)?;
        list.validate()?;
        Ok(list)
    }

    #[test]
    fn minimal_config_still_works() {
        let list = parse("[[mirrors]]\nname = \"geo\"\nurl = \"https://example.org\"\n").unwrap();

        assert_eq!(list.layout, RepositoryLayout::Archlinux);
        assert!(list.architecture().is_none());
        assert!(list.mirrors[0].layout.is_none());
    }

    /// The reason for a general config: mirrors and the architecture they
    /// serve now live together.
    #[test]
    fn configuration_carries_target_architecture() {
        let list = parse(
            "architecture = \"aarch64\"\nlayout = \"alarm\"\n\n[[mirrors]]\nname = \"alarm\"\nurl = \"https://mirror.archlinuxarm.org\"\n",
        )
        .unwrap();

        assert_eq!(list.architecture(), Some("aarch64"));
        assert_eq!(list.layout, RepositoryLayout::Alarm);
    }

    #[test]
    fn rejects_an_architecture_that_is_not_a_tag() {
        // A typo like "x86 64" or an upper-case "AMD64" cannot be a
        // package architecture; a real non-Arch name like `amd64` can.
        let error = parse("architecture = \"x86 64\"\n[[mirrors]]\nname = \"m\"\nurl = \"u\"\n")
            .unwrap_err()
            .to_string();

        assert!(
            error.contains("does not look like a package architecture"),
            "{error}"
        );

        assert!(
            parse("architecture = \"amd64\"\n[[mirrors]]\nname = \"m\"\nurl = \"u\"\n").is_ok(),
            "other distributions' architecture names must be accepted"
        );
    }

    /// A mixed mirrorlist: an archlinux.org mirror next to a local ALARM
    /// copy. A single global layout cannot describe both.
    #[test]
    fn mirrors_may_override_the_layout() {
        let list = parse(
            r#"
[[mirrors]]
name = "geo"
url = "https://geo.mirror.pkgbuild.com"

[[mirrors]]
name = "local-arm"
url = "/srv/arm"
layout = "alarm"
architecture = "aarch64"
"#,
        )
        .unwrap();

        assert_eq!(
            list.mirrors[0].layout(list.layout),
            RepositoryLayout::Archlinux
        );
        assert_eq!(list.mirrors[1].layout(list.layout), RepositoryLayout::Alarm);
    }

    #[test]
    fn mirror_can_declare_which_repositories_it_carries() {
        let list =
            parse("[[mirrors]]\nname = \"partial\"\nurl = \"u\"\nrepositories = [\"extra\"]\n")
                .unwrap();

        let mirror = &list.mirrors[0];

        assert!(mirror.serves("extra", RepositoryLayout::Archlinux, "x86_64"));
        assert!(!mirror.serves("core", RepositoryLayout::Archlinux, "x86_64"));
    }

    #[test]
    fn undeclared_repositories_follow_the_layout() {
        let list = parse("[[mirrors]]\nname = \"full\"\nurl = \"u\"\n").unwrap();

        let mirror = &list.mirrors[0];

        // x86_64 Arch carries multilib; aarch64 does not.
        assert!(mirror.serves("multilib", RepositoryLayout::Archlinux, "x86_64"));
        assert!(!mirror.serves("multilib", RepositoryLayout::Archlinux, "aarch64"));
    }

    #[test]
    fn rejects_an_empty_repository_list() {
        let error = parse("[[mirrors]]\nname = \"m\"\nurl = \"u\"\nrepositories = []\n")
            .unwrap_err()
            .to_string();

        assert!(error.contains("no repositories"), "{error}");
    }

    /// A described (non-Arch) mirror: paths come from the templates, and
    /// the index format from `parser`.
    #[test]
    fn a_generic_mirror_describes_its_own_tree() {
        let list = parse(
            r#"
architecture = "amd64"
parser = "debian"

[[mirrors]]
name = "debian"
url = "https://deb.debian.org/debian"
layout = "generic"
repositories = ["bookworm"]
database_template = "dists/{repo}/main/binary-{arch}/Packages.gz"
package_template = "{filename}"
"#,
        )
        .unwrap();

        let mirror = &list.mirrors[0];

        assert_eq!(
            list.database_path_for(mirror, "bookworm", "amd64"),
            "dists/bookworm/main/binary-amd64/Packages.gz"
        );
        assert_eq!(
            list.package_path_for(mirror, "bookworm", "amd64", "pool/h/hello_2.10-3_amd64.deb"),
            "pool/h/hello_2.10-3_amd64.deb"
        );
        assert_eq!(mirror.parser(&list.parser), "debian");
    }

    /// A mirror that declares its own architecture (a Debian `amd64`
    /// mirror next to an Arch `x86_64` one) uses its own in templates.
    #[test]
    fn a_mirror_may_override_the_architecture() {
        let list = parse(
            r#"
layout = "generic"
database_template = "{repo}/{arch}/index"
package_template = "pool/{arch}/{filename}"

[[mirrors]]
name = "arch"
url = "https://example.org/arch"
repositories = ["core"]
architecture = "x86_64"

[[mirrors]]
name = "debian"
url = "https://example.org/debian"
repositories = ["bookworm"]
architecture = "amd64"
"#,
        )
        .unwrap();

        assert_eq!(
            list.package_path_for(&list.mirrors[1], "bookworm", "x86_64", "p.deb"),
            "pool/amd64/p.deb",
            "the mirror's own architecture must win"
        );
    }

    #[test]
    fn a_generic_mirror_requires_templates() {
        let error = parse("[[mirrors]]\nname = \"m\"\nurl = \"u\"\nlayout = \"generic\"\n")
            .unwrap_err()
            .to_string();

        assert!(error.contains("database_template"), "{error}");
    }

    #[test]
    fn rejects_an_unknown_parser() {
        let error = parse("parser = \"rpm\"\n[[mirrors]]\nname = \"m\"\nurl = \"u\"\n")
            .unwrap_err()
            .to_string();

        assert!(error.contains("unknown parser"), "{error}");
        assert!(error.contains("arch, debian"), "{error}");
    }

    #[test]
    fn carries_any_ignores_repositories_no_mirror_serves() {
        let list = parse(
            r#"
[[mirrors]]
name = "partial"
url = "u"
repositories = ["extra"]
"#,
        )
        .unwrap();

        assert!(list.carries_any("extra", "x86_64"));
        assert!(!list.carries_any("multilib", "x86_64"));
    }
}

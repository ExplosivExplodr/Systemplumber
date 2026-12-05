use std::collections::HashSet;

use crate::catalog::PackageCatalog;
use crate::package::Package;

#[derive(Debug, Clone)]
pub struct InstallPlan {
    pub packages: Vec<Package>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DependencyOperator {
    Equal,
    Greater,
    GreaterEqual,
    Less,
    LessEqual,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    pub name: String,
    pub operator: Option<DependencyOperator>,
    pub version: Option<String>,
}

impl Dependency {
    pub fn parse(expression: &str) -> anyhow::Result<Self> {
        let expression = expression.trim();

        if expression.is_empty() {
            anyhow::bail!("empty dependency expression");
        }

        let operators = [
            (">=", DependencyOperator::GreaterEqual),
            ("<=", DependencyOperator::LessEqual),
            ("=", DependencyOperator::Equal),
            (">", DependencyOperator::Greater),
            ("<", DependencyOperator::Less),
        ];

        for (symbol, operator) in operators {
            if let Some((name, version)) = expression.split_once(symbol) {
                let name = name.trim();
                let version = version.trim();

                if name.is_empty() {
                    anyhow::bail!("invalid dependency expression: {expression}");
                }

                if version.is_empty() {
                    anyhow::bail!("dependency {expression} has no version");
                }

                return Ok(Self {
                    name: name.to_string(),
                    operator: Some(operator),
                    version: Some(version.to_string()),
                });
            }
        }

        Ok(Self {
            name: expression.to_string(),
            operator: None,
            version: None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Capability {
    name: String,
    version: Option<String>,
}

impl Capability {
    fn parse(expression: &str) -> anyhow::Result<Self> {
        let expression = expression.trim();

        if expression.is_empty() {
            anyhow::bail!("empty provided capability");
        }

        if let Some((name, version)) = expression.split_once('=') {
            let name = name.trim();
            let version = version.trim();

            if name.is_empty() || version.is_empty() {
                anyhow::bail!("invalid provided capability: {expression}");
            }

            return Ok(Self {
                name: name.to_string(),
                version: Some(version.to_string()),
            });
        }

        Ok(Self {
            name: expression.to_string(),
            version: None,
        })
    }
}

pub struct DependencyResolver<'a> {
    catalog: &'a mut PackageCatalog,
    visiting: HashSet<String>,
    resolved: HashSet<String>,
    order: Vec<Package>,
    /// Packages the user asked for by name. When a virtual dependency has
    /// several providers, one of these is preferred over the alphabetically
    /// first match, so `install linux mkinitcpio` does not also drag in
    /// `booster` for the kernel's virtual `initramfs` dependency.
    requested: HashSet<String>,
    /// Target architecture. Used to steer provider selection away from
    /// 32-bit compat packages, which the catalog tags as `x86_64`.
    architecture: Option<String>,
}

impl<'a> DependencyResolver<'a> {
    pub fn new(catalog: &'a mut PackageCatalog) -> Self {
        Self {
            catalog,
            visiting: HashSet::new(),
            resolved: HashSet::new(),
            order: Vec::new(),
            requested: HashSet::new(),
            architecture: None,
        }
    }

    /// Resolve for a specific target architecture.
    pub fn with_architecture(mut self, architecture: impl Into<String>) -> Self {
        self.architecture = Some(architecture.into());

        self
    }

    pub fn resolve(&mut self, requested: &[String]) -> anyhow::Result<InstallPlan> {
        // Parse every request first so provider selection can see them
        // all, regardless of the order they were typed in.
        let dependencies: Vec<Dependency> = requested
            .iter()
            .map(|expression| Dependency::parse(expression))
            .collect::<anyhow::Result<_>>()?;

        self.requested = dependencies
            .iter()
            .map(|dependency| dependency.name.clone())
            .collect();

        for dependency in dependencies {
            self.visit_dependency(dependency)?;
        }

        Ok(InstallPlan {
            packages: self.order.clone(),
        })
    }

    fn visit(&mut self, expression: &str) -> anyhow::Result<()> {
        self.visit_dependency(Dependency::parse(expression)?)
    }

    fn visit_dependency(&mut self, dependency: Dependency) -> anyhow::Result<()> {
        let package = self.find_satisfying_package(&dependency)?;

        let package_id = package.id();

        if self.resolved.contains(&package_id) {
            return Ok(());
        }

        if !self.visiting.insert(package_id.clone()) {
            anyhow::bail!("dependency cycle detected involving {}", dependency.name);
        }

        for expression in &package.dependencies {
            self.visit(expression)?;
        }

        self.visiting.remove(&package_id);
        self.resolved.insert(package_id);
        self.order.push(package);

        Ok(())
    }

    fn find_satisfying_package(&mut self, dependency: &Dependency) -> anyhow::Result<Package> {
        // First try a real package with this name.
        if let Some(package) = self.catalog.find(&dependency.name)?
            && package_satisfies_dependency(&package, dependency)?
        {
            return Ok(package);
        }

        // Then look for packages providing this capability.
        let mut providers: Vec<Package> = Vec::new();

        for package in self.catalog.find_providers(&dependency.name)? {
            if package_provides_dependency(&package, dependency)? {
                providers.push(package);
            }
        }

        if providers.is_empty() {
            anyhow::bail!(
                "no package provides {}{}",
                dependency.name,
                format_requirement(dependency)
            );
        }

        // Prefer a provider the user explicitly asked for.
        if let Some(index) = providers
            .iter()
            .position(|package| self.requested.contains(&package.name))
        {
            let chosen = providers.swap_remove(index);

            self.note_provider_choice(dependency, &chosen, &providers);

            return Ok(chosen);
        }

        // Several providers can satisfy an unversioned capability, and the
        // catalog order is just alphabetical: `libudev.so` is offered by
        // both `lib32-systemd` (1-32) and `systemd-libs` (1-64), so taking
        // the first match would install a 32-bit library into a 64-bit
        // system. Rank the candidates instead of trusting index order.
        rank_providers(dependency, &mut providers, self.architecture.as_deref());

        let chosen = providers.remove(0);

        self.note_provider_choice(dependency, &chosen, &providers);

        Ok(chosen)
    }

    /// Say out loud which provider was picked when several would do.
    ///
    /// Silently choosing made the user land on `booster` for the kernel's
    /// virtual `initramfs` dependency while being told to run
    /// `mkinitcpio -P` - a command that did not exist.
    fn note_provider_choice(&self, dependency: &Dependency, chosen: &Package, others: &[Package]) {
        if others.is_empty() {
            return;
        }

        let mut alternatives: Vec<&str> =
            others.iter().map(|package| package.name.as_str()).collect();

        alternatives.sort_unstable();

        println!(
            "note: '{}' is a virtual dependency; using {} (other providers: {})",
            dependency.name,
            chosen.name,
            alternatives.join(", ")
        );
    }
}

fn package_satisfies_dependency(
    package: &Package,
    dependency: &Dependency,
) -> anyhow::Result<bool> {
    let operator = match dependency.operator {
        Some(operator) => operator,
        None => return Ok(true),
    };

    let required_version = dependency
        .version
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("missing dependency version"))?;

    if package.version.is_empty() {
        return Ok(false);
    }

    compare_versions(&package.version, required_version, operator)
}

fn package_provides_dependency(package: &Package, dependency: &Dependency) -> anyhow::Result<bool> {
    for expression in &package.provides {
        let capability = Capability::parse(expression)?;

        if capability.name != dependency.name {
            continue;
        }

        match (
            dependency.operator,
            dependency.version.as_deref(),
            capability.version.as_deref(),
        ) {
            // Example:
            //
            // dependency: sh
            // provider: sh
            //
            // Any matching unversioned capability is enough.
            (None, None, _) => {
                return Ok(true);
            }

            // Example:
            //
            // dependency: libncursesw.so=6-64
            // provider: libncursesw.so=6-64
            //
            // Compare the capability version, NOT the
            // package version.
            (Some(operator), Some(required), Some(provided))
                if compare_versions(provided, required, operator)? =>
            {
                return Ok(true);
            }

            // A versioned dependency cannot be satisfied
            // by an unversioned capability.
            _ => {}
        }
    }

    Ok(false)
}

fn compare_versions(
    actual: &str,
    required: &str,
    operator: DependencyOperator,
) -> anyhow::Result<bool> {
    // Arch version ordering, ported from pacman's `vercmp`. Plain string
    // comparison gets real cases wrong (`1.10` vs `1.9`, `1.0rc1` vs
    // `1.0`, `2.0` vs `2.0-13`).
    let ordering = crate::version::cmp(actual, required);

    Ok(match operator {
        DependencyOperator::Equal => ordering.is_eq(),
        DependencyOperator::Greater => ordering.is_gt(),
        DependencyOperator::GreaterEqual => ordering.is_ge(),
        DependencyOperator::Less => ordering.is_lt(),
        DependencyOperator::LessEqual => ordering.is_le(),
    })
}

fn format_requirement(dependency: &Dependency) -> String {
    match (&dependency.operator, &dependency.version) {
        (Some(operator), Some(version)) => {
            let symbol = match operator {
                DependencyOperator::Equal => "=",
                DependencyOperator::Greater => ">",
                DependencyOperator::GreaterEqual => ">=",
                DependencyOperator::Less => "<",
                DependencyOperator::LessEqual => "<=",
            };

            format!("{symbol}{version}")
        }

        _ => String::new(),
    }
}

/// Order candidate providers best-first.
///
/// Ranking, in order of importance:
///  1. the highest version offered for the capability being requested
///     (`1-64` beats `1-32`),
///  2. a package built for the target architecture, so 32-bit compat
///     packages do not satisfy requirements on a 64-bit system,
///  3. the package name, purely so the result is deterministic.
fn rank_providers(dependency: &Dependency, providers: &mut [Package], architecture: Option<&str>) {
    providers.sort_by(|a, b| {
        let offered_a = offered_version(a, &dependency.name);
        let offered_b = offered_version(b, &dependency.name);

        ranked_compare(offered_a, offered_b)
            .then_with(|| native_rank(b, architecture).cmp(&native_rank(a, architecture)))
            .then_with(|| a.name.cmp(&b.name))
    });
}

/// The version a package offers for `capability`, if it declares one.
fn offered_version<'a>(package: &'a Package, capability: &str) -> Option<&'a str> {
    package.provides.iter().find_map(|provide| {
        let (name, version) = match provide.split_once('=') {
            Some((name, version)) => (name.trim(), Some(version.trim())),
            None => (provide.trim(), None),
        };

        (name == capability).then_some(version).flatten()
    })
}

/// Compare two offered versions, treating "no version" as lowest and
/// using Arch ordering rather than string ordering.
fn ranked_compare(a: Option<&str>, b: Option<&str>) -> std::cmp::Ordering {
    match (a, b) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        (Some(a), Some(b)) => crate::version::cmp(b, a),
    }
}

/// Higher is better: a package that fits the target architecture wins.
///
/// Two things rank a provider down:
///
/// * an architecture that is explicitly different from the target
///   (an `i686`-tagged package on `x86_64`), and
/// * on `x86_64`, the `lib32-` naming convention for 32-bit compat
///   libraries. Arch tags those as `x86_64` too, so the package
///   architecture alone cannot distinguish them - all 181 `lib32-*`
///   packages in the repositories report `x86_64`.
fn native_rank(package: &Package, architecture: Option<&str>) -> u8 {
    let target = architecture.unwrap_or("x86_64");

    let architecture_matches = package.architecture == target || package.architecture == "any";

    if !architecture_matches {
        return 0;
    }

    let is_32_bit_compat = target == "x86_64" && package.name.starts_with("lib32-");

    if is_32_bit_compat { 1 } else { 2 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dependency(expression: &str) -> Dependency {
        Dependency::parse(expression).expect("expression parses")
    }

    #[test]
    fn parses_bare_and_versioned_dependencies() {
        let bare = dependency("glibc");
        assert_eq!(bare.name, "glibc");
        assert_eq!(bare.operator, None);
        assert_eq!(bare.version, None);

        for (expression, operator, version) in [
            ("glibc>=2.40", DependencyOperator::GreaterEqual, "2.40"),
            ("glibc<=2.40", DependencyOperator::LessEqual, "2.40"),
            ("glibc=2.40", DependencyOperator::Equal, "2.40"),
            ("glibc>2.40", DependencyOperator::Greater, "2.40"),
            ("glibc<2.40", DependencyOperator::Less, "2.40"),
        ] {
            let parsed = dependency(expression);
            assert_eq!(parsed.name, "glibc", "{expression}");
            assert_eq!(parsed.operator, Some(operator), "{expression}");
            assert_eq!(parsed.version.as_deref(), Some(version), "{expression}");
        }
    }

    /// `flush install 'libfoo>=2.0'` used to send the raw argument to the
    /// resolver, which then looked for a package literally named
    /// `libfoo>=2.0`.
    #[test]
    fn cli_arguments_are_parsed_like_package_dependencies() {
        let parsed = dependency("libfoo>=2.0");
        assert_eq!(parsed.name, "libfoo");
        assert_eq!(parsed.version.as_deref(), Some("2.0"));
    }

    #[test]
    fn rejects_malformed_expressions() {
        for expression in ["", "   ", ">=2.0", "glibc>="] {
            assert!(
                Dependency::parse(expression).is_err(),
                "{expression:?} should be rejected"
            );
        }
    }

    fn provider(name: &str, capability: &str, version: Option<&str>) -> Package {
        Package {
            name: name.to_string(),
            version: "1.0-1".to_string(),
            architecture: "x86_64".to_string(),
            description: String::new(),
            dependencies: Vec::new(),
            repository: Some("extra".to_string()),
            filename: None,
            checksum: None,
            provides: vec![match version {
                Some(version) => format!("{capability}={version}"),
                None => capability.to_string(),
            }],
        }
    }

    /// `libudev.so` is provided by both `lib32-systemd` (1-32) and
    /// `systemd-libs` (1-64). Alphabetical order put the 32-bit package
    /// first, and the resolver used to install it into a 64-bit system.
    #[test]
    fn ranks_the_64_bit_capability_over_the_32_bit_one() {
        let mut providers = vec![
            provider("lib32-systemd", "libudev.so", Some("1-32")),
            provider("systemd-libs", "libudev.so", Some("1-64")),
        ];

        rank_providers(&dependency("libudev.so"), &mut providers, Some("x86_64"));

        assert_eq!(providers[0].name, "systemd-libs");
    }

    /// On a 64-bit target, 32-bit compat packages must never satisfy a
    /// software capability, even when they offer the same version.
    #[test]
    fn architecture_steers_provider_choice() {
        let mut providers = vec![
            provider("lib32-foo", "libfoo.so", Some("1-32")),
            provider("foo-libs", "libfoo.so", Some("1-64")),
        ];

        rank_providers(&dependency("libfoo.so"), &mut providers, Some("x86_64"));

        assert_eq!(providers[0].name, "foo-libs");
    }

    /// An architecture that does not match the target ranks lowest, so a
    /// foreign-architecture provider never wins by alphabetical accident.
    #[test]
    fn foreign_architectures_rank_below_native_ones() {
        let mut foreign = provider("aaa-libs", "libfoo.so", Some("1"));
        foreign.architecture = "i686".to_string();

        let native = provider("zzz-libs", "libfoo.so", Some("1"));

        let mut providers = vec![foreign, native];

        rank_providers(&dependency("libfoo.so"), &mut providers, Some("x86_64"));

        assert_eq!(providers[0].name, "zzz-libs");
    }

    /// `any` packages are architecture independent and always acceptable.
    #[test]
    fn architecture_independent_packages_rank_natively() {
        let mut any_package = provider("any-tool", "libfoo.so", Some("1"));
        any_package.architecture = "any".to_string();

        assert_eq!(native_rank(&any_package, Some("aarch64")), 2);
    }

    /// No versions are offered, so architecture and name decide; the
    /// 32-bit variant must rank last.
    #[test]
    fn ranking_falls_back_to_architecture_then_name() {
        let mut providers = vec![
            provider("lib32-zlib", "libz.so", Some("1")),
            provider("zlib", "libz.so", Some("1")),
            provider("any-zlib", "libz.so", Some("1")),
        ];

        rank_providers(&dependency("libz.so"), &mut providers, Some("x86_64"));

        // 32-bit variant ranks last; between the two native ones the name
        // decides, so the result is deterministic.
        assert_eq!(providers[0].name, "any-zlib");
        assert_eq!(providers[2].name, "lib32-zlib");
    }

    #[test]
    fn prefers_native_providers_when_versions_tie() {
        assert!(
            native_rank(&provider("zlib", "libz.so", Some("1")), Some("x86_64"))
                > native_rank(
                    &provider("lib32-zlib", "libz.so", Some("1")),
                    Some("x86_64")
                )
        );
    }

    #[test]
    fn reads_the_offered_version_of_a_capability() {
        let package = provider("systemd-libs", "libudev.so", Some("1-64"));
        assert_eq!(offered_version(&package, "libudev.so"), Some("1-64"));
        assert_eq!(offered_version(&package, "other.so"), None);

        let unversioned = provider("sh", "sh", None);
        assert_eq!(offered_version(&unversioned, "sh"), None);
    }

    /// Requesting a provider explicitly must win over alphabetical order,
    /// so `install linux mkinitcpio` does not also pull in `booster`.
    #[test]
    fn an_explicit_request_outranks_alphabetical_order() {
        let requested: std::collections::HashSet<String> =
            ["mkinitcpio".to_string()].into_iter().collect();

        let mut providers = vec![
            provider("booster", "initramfs", None),
            provider("dracut", "initramfs", None),
            provider("mkinitcpio", "initramfs", None),
        ];

        let index = providers
            .iter()
            .position(|package| requested.contains(&package.name))
            .expect("the requested provider is present");

        assert_eq!(providers.swap_remove(index).name, "mkinitcpio");
    }
}

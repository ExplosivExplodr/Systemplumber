pub mod arch;
pub mod debian;

/// Parse a repository index in the format `parser` names.
///
/// A new distribution format is one more arm here plus a parser module;
/// nothing else in `flush` needs to change.
pub fn parse_repository(parser: &str, data: &[u8]) -> anyhow::Result<Vec<crate::package::Package>> {
    match parser {
        "arch" => arch::parse_repository(data),
        "debian" => debian::parse_repository(data),
        other => anyhow::bail!("unknown repository parser '{other}'"),
    }
}

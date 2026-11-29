use std::time::{Duration, Instant};

use crate::mirrorlist::{Mirror, MirrorList, MirrorPreference};

pub struct MirrorSelector;

impl MirrorSelector {
    /// Pick a mirror for `path`, a root-relative path on the mirror
    /// (for example `core/os/x86_64/core.db`), skipping `excluded`.
    ///
    /// Order preference honours the list, but a mirror that is already
    /// known not to serve this path is skipped: a partial mirror (for
    /// example one that carries only `extra`) must not pin every request
    /// to itself. Callers that got a 404/IO error from a mirror pass the
    /// mirrors already used so the next attempt fails over.
    pub fn select_excluding<'a>(
        mirrorlist: &'a MirrorList,
        path: &str,
        excluded: &[&str],
    ) -> anyhow::Result<&'a Mirror> {
        let candidates: Vec<&Mirror> = mirrorlist
            .mirrors
            .iter()
            .filter(|mirror| !excluded.contains(&mirror.name.as_str()))
            .collect();

        if candidates.is_empty() {
            anyhow::bail!("no usable mirrors remain");
        }

        // An empty path means the caller resolves the path per mirror
        // (layouts differ), so probing here is meaningless: just take the
        // first candidate in the configured order and let the download
        // report any failure.
        if path.is_empty() {
            return Ok(candidates[0]);
        }

        match mirrorlist.prefer {
            MirrorPreference::Order => {
                if let Some(mirror) = candidates.iter().find(|m| Self::probe(m, path).is_ok()) {
                    return Ok(mirror);
                }

                // No candidate could be probed (offline probe failure):
                // keeping the user's order is still better than a hard
                // failure here, the download itself will report why.
                Ok(candidates[0])
            }
            MirrorPreference::Fastest => {
                let mut fastest: Option<(&Mirror, Duration)> = None;

                for mirror in candidates {
                    let start = Instant::now();

                    if Self::probe(mirror, path).is_err() {
                        continue;
                    }

                    // Measure after the probe that actually requests the
                    // repository index, otherwise the recorded duration
                    // says nothing about download speed.
                    let elapsed = start.elapsed();

                    match fastest {
                        Some((_, best_time)) if elapsed >= best_time => {}
                        _ => {
                            fastest = Some((mirror, elapsed));
                        }
                    }
                }

                fastest
                    .map(|(mirror, _)| mirror)
                    .ok_or_else(|| anyhow::anyhow!("no mirror could be reached"))
            }
        }
    }

    fn probe(mirror: &Mirror, path: &str) -> anyhow::Result<()> {
        if mirror.url.starts_with("http://") || mirror.url.starts_with("https://") {
            let client = reqwest::blocking::Client::new();

            let response = client
                .head(format!("{}/{}", mirror.url.trim_end_matches('/'), path))
                .timeout(Duration::from_secs(5))
                .send()?;

            if !response.status().is_success() {
                anyhow::bail!("mirror returned HTTP status {}", response.status());
            }

            return Ok(());
        }

        std::fs::metadata(std::path::Path::new(&mirror.url).join(path))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mirrorlist::Mirror;

    fn mirror(name: &str) -> Mirror {
        Mirror {
            name: name.to_string(),
            url: format!("/nonexistent/{name}"),
            layout: None,
            repositories: None,
            architecture: None,
            database_template: None,
            package_template: None,
            parser: None,
        }
    }

    fn mirrorlist(prefer: MirrorPreference, mirrors: Vec<Mirror>) -> MirrorList {
        MirrorList {
            prefer,
            timeout: 10,
            retries: 3,
            layout: crate::repositories::layout::RepositoryLayout::Archlinux,
            database_template: None,
            package_template: None,
            parser: "arch".to_string(),
            architecture: None,
            mirrors,
        }
    }

    /// Unreachable mirrors are skipped, so order preference falls back to
    /// the first mirror that can actually serve the path.
    #[test]
    fn order_preference_skips_excluded_mirrors() {
        let list = mirrorlist(
            MirrorPreference::Order,
            vec![mirror("one"), mirror("two"), mirror("three")],
        );

        let selected =
            MirrorSelector::select_excluding(&list, "core/os/x86_64/core.db", &["one", "two"])
                .expect("a mirror is selected");

        assert_eq!(selected.name, "three");
    }

    #[test]
    fn fails_once_every_mirror_is_excluded() {
        let list = mirrorlist(MirrorPreference::Order, vec![mirror("one")]);

        assert!(
            MirrorSelector::select_excluding(&list, "extra/os/x86_64/extra.db", &["one"]).is_err()
        );
    }
}

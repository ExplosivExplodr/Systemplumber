use crate::mirror::MirrorClient;
use crate::mirror_selector::MirrorSelector;
use crate::mirrorlist::MirrorList;
use crate::package::Package;

pub struct ArchRepository {
    name: String,
    architecture: String,
}

impl ArchRepository {
    pub fn new(name: impl Into<String>, architecture: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            architecture: architecture.into(),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn sync(&self, mirrorlist: &MirrorList) -> anyhow::Result<Vec<Package>> {
        let client = MirrorClient::for_mirrorlist(mirrorlist)?;

        let mut failures: Vec<String> = Vec::new();
        let mut tried: Vec<String> = Vec::new();

        // The index data plus the parser the serving mirror asked for: a
        // mirrorlist may mix Arch (`.db` tar) with Debian (`Packages.gz`).
        let (data, parser) = loop {
            // Each mirror may use a different layout (an archlinux.org
            // mirror next to a local ALARM copy), so the path is resolved
            // per mirror rather than from a single global setting.
            let excluded: Vec<&str> = tried.iter().map(String::as_str).collect();

            let mirror = match MirrorSelector::select_excluding(mirrorlist, "", &excluded) {
                Ok(mirror) => mirror,
                Err(error) if !failures.is_empty() => {
                    anyhow::bail!(
                        "could not fetch {}: {} ({}); last error: {error}",
                        self.name,
                        failures.join("; "),
                        failures.len(),
                    );
                }
                Err(error) => return Err(error),
            };

            tried.push(mirror.name.clone());

            let layout = mirror.layout(mirrorlist.layout);

            // A mirror may declare the repositories it carries; do not
            // waste a request (and a failure) on one it does not serve.
            if !mirror.serves(&self.name, layout, &self.architecture) {
                failures.push(format!("{}: does not carry {}", mirror.name, self.name));
                continue;
            }

            // Layout templates can be per mirror, so the path is resolved
            // against the mirror rather than the global setting.
            let path = mirrorlist.database_path_for(mirror, &self.name, &self.architecture);

            println!("Selected mirror for {}: {}", self.name, mirror.name);
            println!(
                "Fetching {} repository index ({}): {path}",
                mirror.parser(&mirrorlist.parser),
                self.name
            );

            match client.fetch_bytes(mirror, &path) {
                Ok(data) => break (data, mirror.parser(&mirrorlist.parser).to_string()),
                Err(error) => {
                    println!("Mirror {} failed: {error}", mirror.name);
                    failures.push(format!("{}: {error}", mirror.name));
                }
            }
        };

        println!("Downloaded {} bytes from {}", data.len(), self.name);

        let packages = crate::parsers::parse_repository(&parser, &data[..])?;

        println!("Parsed {} packages from {}", packages.len(), self.name);

        Ok(packages)
    }
}

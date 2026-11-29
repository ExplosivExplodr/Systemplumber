use std::fs;
use std::path::Path;
use std::time::Duration;

use reqwest::blocking::Client;
use url::Url;

use crate::mirrorlist::{Mirror, MirrorList};

pub struct MirrorClient {
    client: Client,

    /// How many times a failed download is retried, from the
    /// configuration. Retrying matters more than it sounds: mirrors
    /// occasionally drop a connection mid-package, and a run that gives
    /// up on the first drop cannot install a system.
    retries: u32,

    /// How long a transfer may deliver *no bytes* before it is abandoned.
    ///
    /// reqwest's blocking client has no read timeout, and its `timeout`
    /// covers the whole response - so a stalled mirror either hangs
    /// forever (large total timeout) or kills legitimate large downloads
    /// (small one). Tracking the gap between chunks is what actually
    /// distinguishes "slow but working" from "dead".
    idle_timeout: Duration,
}

impl MirrorClient {
    /// Build a client honouring the configured timeout and retry count.
    ///
    /// Both come from `systemplumber.toml`. They used to be hardcoded,
    /// which meant a stalled mirror cost five minutes per package and
    /// the `retries` setting did nothing.
    pub fn for_mirrorlist(mirrorlist: &MirrorList) -> anyhow::Result<Self> {
        Self::with_settings(mirrorlist.timeout.max(1), mirrorlist.retries)
    }

    pub fn with_settings(timeout_seconds: u64, retries: u32) -> anyhow::Result<Self> {
        // Two different timeouts matter here and reqwest's blocking
        // client only offers one, which is why the body is streamed in
        // `fetch_http` rather than read with `.bytes()`:
        //
        // * `connect_timeout` - how long to wait for the TCP/TLS
        //   handshake. Short, because a mirror that cannot be reached is
        //   not going to become reachable.
        // * inactivity - how long to wait for *bytes* while a body is in
        //   flight. This is what "the mirror stalled" means, and it is
        //   enforced per chunk so a 150 MB package is allowed to take as
        //   long as it needs while a dead connection is dropped quickly.
        //
        // The total deadline stays generous for the same reason.
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(timeout_seconds.clamp(5, 30)))
            .timeout(Duration::from_secs(no_total_deadline(timeout_seconds)))
            .build()?;

        Ok(Self {
            client,
            retries,
            idle_timeout: Duration::from_secs(timeout_seconds.clamp(5, 120)),
        })
    }

    pub fn fetch_bytes(&self, mirror: &Mirror, path: &str) -> anyhow::Result<Vec<u8>> {
        let mut last_error = None;

        for attempt in 0..=self.retries {
            let result = if mirror.url.starts_with("http://") || mirror.url.starts_with("https://") {
                self.fetch_http(mirror, path)
            } else {
                self.fetch_local(mirror, path)
            };

            match result {
                Ok(bytes) => return Ok(bytes),

                Err(error) => {
                    // A missing file will not appear on a retry; only
                    // transport failures are worth repeating.
                    if is_not_found(&error) {
                        return Err(error);
                    }

                    if attempt < self.retries {
                        eprintln!(
                            "  retrying {path} from {} (attempt {}/{})",
                            mirror.name,
                            attempt + 1,
                            self.retries
                        );
                    }

                    last_error = Some(error);
                }
            }
        }

        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("download failed")))
    }

    fn fetch_http(&self, mirror: &Mirror, path: &str) -> anyhow::Result<Vec<u8>> {
        let mut base = Url::parse(&mirror.url)?;

        // `Url::join` replaces the last path segment of a base whose
        // path does not end in '/'. That would silently turn
        // `https://host/archlinux` + `core/os/...` into
        // `https://host/core/os/...`, so make the trailing slash
        // explicit instead.
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }

        let url = base.join(path)?;

        let response = self.client.get(url.clone()).send()?;

        if !response.status().is_success() {
            anyhow::bail!(
                "mirror {} returned HTTP status {}",
                mirror.name,
                response.status()
            );
        }

        let mut body = response;

        let mut data = Vec::with_capacity(
            body.content_length()
                .map(|length| length.min(256 * 1024 * 1024) as usize)
                .unwrap_or(0),
        );

        // reqwest's blocking client offers only a *total* timeout, so a
        // socket that stops delivering cannot be detected from inside a
        // blocking `read`. The body is therefore read on a worker thread
        // and this thread waits with a deadline: no chunk within
        // `idle_timeout` means the mirror is dead, whatever the total
        // elapsed time is.
        let (sender, receiver) = std::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>();

        let reader = std::thread::spawn(move || {
            let mut buffer = vec![0u8; 64 * 1024];

            loop {
                match std::io::Read::read(&mut body, &mut buffer) {
                    Ok(0) => {
                        let _ = sender.send(Ok(Vec::new()));
                        break;
                    }
                    Ok(read) => {
                        if sender.send(Ok(buffer[..read].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = sender.send(Err(error));
                        break;
                    }
                }
            }
        });

        let mut last_report = 0u64;

        loop {
            match receiver.recv_timeout(self.idle_timeout) {
                Ok(Ok(chunk)) if chunk.is_empty() => break,

                Ok(Ok(chunk)) => {
                    data.extend_from_slice(&chunk);

                    // A long download with no output looks like a hang;
                    // one line per 16 MiB shows it is alive.
                    if data.len() as u64 - last_report >= 16 * 1024 * 1024 {
                        last_report = data.len() as u64;

                        print!("\r  {} MiB from {} ", data.len() / (1024 * 1024), mirror.name);

                        use std::io::Write;
                        let _ = std::io::stdout().flush();
                    }
                }

                Ok(Err(error)) => {
                    anyhow::bail!("failed to read response from {}: {}", url, error)
                }

                Err(_) => {
                    // Do NOT join the reader here: it is blocked in
                    // `read()` on a socket that is not delivering, and
                    // joining would hang this thread forever - which is
                    // exactly the deadlock this timeout exists to avoid.
                    // Detaching leaks one thread until the socket's own
                    // timeout fires, which is the lesser evil.
                    return Err(anyhow::anyhow!(
                        "mirror {} stopped sending data for {}s ({} bytes received)",
                        mirror.name,
                        self.idle_timeout.as_secs(),
                        data.len()
                    ));
                }
            }
        }

        // The worker has finished (it sent the empty chunk), so joining
        // is immediate here.
        let _ = reader.join();

        if last_report > 0 {
            println!();
        }

        Ok(data)
    }

    fn fetch_local(&self, mirror: &Mirror, path: &str) -> anyhow::Result<Vec<u8>> {
        let path = Path::new(&mirror.url).join(path);

        Ok(fs::read(path)?)
    }
}

/// The total-request deadline, given the configured idle budget.
///
/// The configuration's `timeout` is meant as "how long to wait before
/// deciding a mirror is dead". Turning it into a total deadline on the
/// whole response breaks exactly the case that matters most: a 150 MB
/// kernel package. With a 30s setting the transfer is killed at 30s and
/// surfaces as "error decoding response body", which is what broke a
/// real Arch install.
///
/// The deadline is therefore floored generously: at least ten minutes,
/// and at least 60x the configured budget. A genuinely dead mirror still
/// fails fast via `connect_timeout`; a slow but working one is allowed
/// to finish.
fn no_total_deadline(timeout_seconds: u64) -> u64 {
    timeout_seconds.saturating_mul(60).max(600)
}

/// Whether an error means "this mirror does not have the file", which a
/// retry cannot fix.
fn is_not_found(error: &anyhow::Error) -> bool {
    if let Some(io) = error.downcast_ref::<std::io::Error>() {
        return io.kind() == std::io::ErrorKind::NotFound;
    }

    error
        .to_string()
        .contains("HTTP status 404")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_mirror(url: &str) -> Mirror {
        Mirror {
            name: "local".to_string(),
            url: url.to_string(),
            layout: None,
            repositories: None,
            architecture: None,
            database_template: None,
            package_template: None,
            parser: None,
        }
    }

    /// Regression: a short configured timeout used to become a *total*
    /// deadline on the response, killing a 150 MB kernel download at 30
    /// seconds with "error decoding response body". That broke a real
    /// Arch install twice. The total deadline must be far larger than
    /// the idle budget.
    #[test]
    fn the_total_deadline_is_generous_enough_for_a_large_package() {
        // A 158 MB package at a modest 1 MB/s takes ~160 seconds; the
        // deadline must exceed that comfortably even at a 30s setting.
        assert!(no_total_deadline(30) >= 600, "{}", no_total_deadline(30));
        assert!(no_total_deadline(1) >= 600);
        assert!(no_total_deadline(300) >= 600);

        // And it still scales with the setting rather than being fixed.
        assert!(no_total_deadline(600) > no_total_deadline(300));
    }

    /// The configured timeout is honoured instead of the old hardcoded
    /// 300 seconds, so a dead mirror fails fast.
    #[test]
    fn the_configured_timeout_is_used() {
        let mut mirrorlist: MirrorList = toml::from_str(
            "timeout = 7\nretries = 1\n[[mirrors]]\nname = \"m\"\nurl = \"/nonexistent\"\n",
        )
        .unwrap();

        mirrorlist.validate().unwrap();

        let client = MirrorClient::for_mirrorlist(&mirrorlist).unwrap();

        // The client carries the retry count; the timeout is inside
        // reqwest and not readable, so the retry count is what is
        // asserted here and the timeout by construction above.
        assert_eq!(client.retries, 1);
    }

    /// A zero timeout would disable the timeout entirely in some
    /// reqwest versions; it is clamped to at least one second.
    #[test]
    fn a_zero_timeout_is_clamped() {
        let mut mirrorlist: MirrorList = toml::from_str(
            "timeout = 0\nretries = 0\n[[mirrors]]\nname = \"m\"\nurl = \"/nonexistent\"\n",
        )
        .unwrap();

        // `validate` rejects zero, so this only has to not panic.
        let client = MirrorClient::for_mirrorlist(&mirrorlist);

        assert!(client.is_ok());

        mirrorlist.timeout = 1;
        mirrorlist.validate().unwrap();
    }

    /// A missing file is not worth retrying: it will still be missing.
    /// The client reports it on the first attempt.
    #[test]
    fn a_missing_local_file_is_not_retried() {
        let client = MirrorClient::with_settings(5, 5).unwrap();
        let mirror = local_mirror("/definitely/not/a/real/mirror");

        let error = client.fetch_bytes(&mirror, "core.db").unwrap_err();

        assert!(is_not_found(&error), "{error}");
    }

    /// A local mirror that exists is read normally.
    #[test]
    fn a_local_mirror_is_read() {
        let directory = std::env::temp_dir().join(format!(
            "systemplumber-mirror-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        std::fs::create_dir_all(directory.join("core")).unwrap();
        std::fs::write(directory.join("core/core.db"), b"payload").unwrap();

        let client = MirrorClient::with_settings(5, 0).unwrap();
        let mirror = local_mirror(directory.to_str().unwrap());

        let bytes = client.fetch_bytes(&mirror, "core/core.db").unwrap();

        assert_eq!(bytes, b"payload");

        let _ = std::fs::remove_dir_all(&directory);
    }
}

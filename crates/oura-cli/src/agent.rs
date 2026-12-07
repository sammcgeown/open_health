//! `oura agent` — the long-running Mac side of the k8s deployment
//! (docs/kubernetes-deployment.md, Component 1). Every interval it syncs the ring over
//! Bluetooth into the local DB (`oura sync`, as a child process) and then pushes the
//! new rows to the dashboard server (`oura push`). Meant to run as a per-user
//! LaunchAgent (deploy/macos/), which is where the Bluetooth permission lives.
//!
//! The agent keeps no state of its own: the local DB is the source of truth and the
//! server owns the push watermark.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{anyhow, bail, Context, Result};

/// Where the ingest bearer token comes from. Never argv.
#[derive(Debug, Clone)]
pub enum TokenSource {
    /// A file holding the token (should be mode 0600).
    File(PathBuf),
    /// A macOS Keychain generic password with this service name, read with
    /// `security find-generic-password -s <service> -w`.
    Keychain(String),
}

impl TokenSource {
    pub fn from_args(file: Option<PathBuf>, keychain: Option<String>) -> Result<Self> {
        match (file, keychain) {
            (Some(f), None) => Ok(Self::File(f)),
            (None, Some(k)) => Ok(Self::Keychain(k)),
            (None, None) => bail!(
                "no ingest token: pass --token-file FILE (or $OURA_INGEST_TOKEN_FILE) or \
                 --token-keychain SERVICE"
            ),
            (Some(_), Some(_)) => bail!("pass only one of --token-file and --token-keychain"),
        }
    }

    /// Read the token. Called per push, so a rotated token is picked up without a
    /// restart.
    pub fn read(&self) -> Result<String> {
        let token = match self {
            Self::File(path) => std::fs::read_to_string(path)
                .with_context(|| format!("reading ingest token file {}", path.display()))?,
            Self::Keychain(service) => keychain_password(service)?,
        };
        let token = token.trim().to_string();
        if token.is_empty() {
            bail!("ingest token is empty");
        }
        Ok(token)
    }

    /// Warn (once, at startup) if a token file is readable by other users.
    pub fn warn_if_exposed(&self) {
        #[cfg(unix)]
        if let Self::File(path) = self {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(path) {
                if meta.permissions().mode() & 0o077 != 0 {
                    tracing::warn!(
                        "{} is readable by other users; run `chmod 600 {}`",
                        path.display(),
                        path.display()
                    );
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn keychain_password(service: &str) -> Result<String> {
    let out = std::process::Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-w"])
        .output()
        .context("running /usr/bin/security")?;
    if !out.status.success() {
        bail!(
            "no Keychain item for service {service:?} ({}); add one with \
             `security add-generic-password -s {service} -a open-health -w`",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(not(target_os = "macos"))]
fn keychain_password(_service: &str) -> Result<String> {
    bail!("--token-keychain is only supported on macOS; use --token-file")
}

/// Parse `90`, `90s`, `15m` or `1h` (a bare number is seconds).
pub fn parse_interval(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    let (num, unit) = match s.find(|c: char| !c.is_ascii_digit()) {
        Some(i) => s.split_at(i),
        None => (s, "s"),
    };
    let n: u64 = num.parse().map_err(|_| format!("invalid duration {s:?}"))?;
    let secs = match unit {
        "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        _ => return Err(format!("invalid duration {s:?} (use e.g. 90s, 15m, 1h)")),
    };
    if secs < 60 {
        return Err("interval must be at least 60 s".into());
    }
    Ok(Duration::from_secs(secs))
}

pub struct AgentOpts {
    pub db: PathBuf,
    pub name: String,
    pub key_file: Option<PathBuf>,
    pub server: String,
    pub token: TokenSource,
    pub interval: Duration,
    pub sync_timeout: Duration,
    /// Run the Bluetooth sync before each push (off with --no-sync).
    pub sync: bool,
    /// One cycle, then exit (non-zero if a step failed).
    pub once: bool,
}

pub async fn run(opts: AgentOpts) -> Result<()> {
    if opts.sync {
        if !cfg!(feature = "ble") {
            bail!("this oura binary was built without Bluetooth (`ble` feature); use --no-sync");
        }
        if opts.key_file.is_none() {
            bail!(
                "syncing needs the ring auth key: pass --key-file, or keep oura.key next to \
                 the database ({})",
                opts.db.display()
            );
        }
    }
    opts.token.warn_if_exposed();
    tracing::info!(
        "agent started: {} every {} min → {} (db {})",
        if opts.sync { "sync + push" } else { "push" },
        opts.interval.as_secs() / 60,
        opts.server,
        opts.db.display()
    );

    loop {
        let started = SystemTime::now();
        let ok = tokio::select! {
            ok = cycle(&opts) => ok,
            _ = shutdown_signal() => {
                tracing::info!("agent stopping");
                return Ok(());
            }
        };
        if opts.once {
            return if ok {
                Ok(())
            } else {
                Err(anyhow!("agent cycle failed (see log above)"))
            };
        }
        if !wait_until(started + opts.interval).await {
            tracing::info!("agent stopping");
            return Ok(());
        }
    }
}

/// One sync → push. Both steps always run (a failed sync still pushes anything a
/// previous cycle couldn't deliver); returns whether both succeeded.
async fn cycle(opts: &AgentOpts) -> bool {
    let mut ok = true;
    if opts.sync {
        let (db, name, key, timeout) = (
            opts.db.clone(),
            opts.name.clone(),
            opts.key_file.clone(),
            opts.sync_timeout,
        );
        let res = tokio::task::spawn_blocking(move || {
            crate::sync_runner::run_sync(&db, &name, key.as_deref(), timeout)
        })
        .await;
        match res {
            Ok(Ok(msg)) => tracing::info!("sync: {msg}"),
            Ok(Err(e)) => {
                ok = false;
                tracing::warn!("sync failed: {e:#}");
            }
            Err(e) => {
                ok = false;
                tracing::warn!("sync task failed: {e}");
            }
        }
    }

    let token = match opts.token.read() {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!("push skipped: {e:#}");
            return false;
        }
    };
    let (db, server) = (opts.db.clone(), opts.server.clone());
    match tokio::task::spawn_blocking(move || push_once(&db, &server, &token)).await {
        Ok(Ok(s)) => tracing::info!(
            "push: {} new event(s), {} new reading(s) across {} serial(s)",
            s.events_inserted,
            s.readings_inserted,
            s.serials
        ),
        Ok(Err(e)) => {
            ok = false;
            tracing::warn!("push failed: {e:#}");
        }
        Err(e) => {
            ok = false;
            tracing::warn!("push task failed: {e}");
        }
    }
    ok
}

fn push_once(db: &Path, server: &str, token: &str) -> Result<crate::push::PushSummary> {
    if !db.exists() {
        bail!(
            "{} doesn't exist yet (no sync has written it)",
            db.display()
        );
    }
    crate::push::run(db, server, token)
}

/// Sleep until the wall-clock `due` time. Polls in short steps against
/// `SystemTime` rather than one long `tokio::time::sleep`, because the monotonic
/// clock stops while a Mac is asleep: after a night with the lid closed, a single
/// 15 min sleep could still have most of its time to run. Returns false on a
/// shutdown signal.
async fn wait_until(due: SystemTime) -> bool {
    loop {
        let left = match due.duration_since(SystemTime::now()) {
            Ok(d) if !d.is_zero() => d,
            _ => return true,
        };
        tokio::select! {
            _ = tokio::time::sleep(left.min(Duration::from_secs(30))) => {}
            _ = shutdown_signal() => return false,
        }
    }
}

/// Ctrl-C, or SIGTERM (what `launchctl bootout` sends).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intervals_parse() {
        assert_eq!(parse_interval("15m").unwrap(), Duration::from_secs(900));
        assert_eq!(parse_interval("900").unwrap(), Duration::from_secs(900));
        assert_eq!(parse_interval("1h").unwrap(), Duration::from_secs(3600));
        assert_eq!(parse_interval("90s").unwrap(), Duration::from_secs(90));
        assert!(parse_interval("30s").is_err()); // below the floor
        assert!(parse_interval("15x").is_err());
        assert!(parse_interval("m").is_err());
    }

    #[test]
    fn token_source_needs_exactly_one() {
        assert!(TokenSource::from_args(None, None).is_err());
        assert!(TokenSource::from_args(Some("t".into()), Some("k".into())).is_err());
        assert!(matches!(
            TokenSource::from_args(Some("t".into()), None).unwrap(),
            TokenSource::File(_)
        ));
    }

    #[test]
    fn token_file_is_trimmed_and_must_not_be_empty() {
        let dir = std::env::temp_dir().join(format!("oura-agent-token-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("t");
        std::fs::write(&f, "abc123\n").unwrap();
        assert_eq!(TokenSource::File(f.clone()).read().unwrap(), "abc123");
        std::fs::write(&f, "  \n").unwrap();
        assert!(TokenSource::File(f).read().is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

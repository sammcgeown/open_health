//! `oura agent` — the long-running Mac side of the k8s deployment
//! (docs/kubernetes-deployment.md, Component 1). Every interval it syncs the ring over
//! Bluetooth into the local DB (`oura sync`, as a child process) and then pushes the
//! new rows to the dashboard server (`oura push`). Meant to run as a per-user
//! LaunchAgent (deploy/macos/), which is where the Bluetooth permission lives.
//!
//! Between cycles it also long-polls the server for *commands* (phase 5: the
//! dashboard's Sync button and capability toggles in remote mode, see
//! `commands.rs`), runs them against the ring and reports the outcome. A shared
//! lock keeps a command and a scheduled cycle from using Bluetooth at once.
//!
//! The agent keeps no state of its own: the local DB is the source of truth and the
//! server owns the push watermark.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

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
    /// Notify below this battery percent (None: off).
    pub battery_alert: Option<u8>,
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

    let opts = Arc::new(opts);
    let ble = Arc::new(tokio::sync::Mutex::new(Ring {
        last_scheduled: None,
        battery: opts.battery_alert.map(crate::battery::Alert::new),
    }));
    // commands from the dashboard (remote mode); not for a one-shot run
    let commands = (!opts.once).then(|| tokio::spawn(command_loop(opts.clone(), ble.clone())));
    let result = scheduled_loop(&opts, &ble).await;
    if let Some(task) = commands {
        task.abort();
    }
    result
}

/// Held while anything uses Bluetooth, so a dashboard command and a scheduled cycle
/// never talk to the ring at once.
type RingLock = tokio::sync::Mutex<Ring>;

/// State kept under the Bluetooth lock.
#[derive(Default)]
struct Ring {
    /// When the last scheduled cycle finished, and what it did. A Sync command that
    /// had to wait for that cycle reports it instead of syncing again straight after.
    last_scheduled: Option<(Instant, Outcome)>,
    /// The low-battery alert's state across syncs (None: alerts off).
    battery: Option<crate::battery::Alert>,
}

impl Ring {
    /// After a sync: notify if the newest battery reading has dropped below the
    /// threshold (once per discharge; see `battery::Alert`).
    fn check_battery(&mut self, db: &Path) {
        let Some(alert) = self.battery.as_mut() else { return };
        let reading = match crate::battery::latest(db) {
            Ok(Some(r)) => r,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!("battery check skipped: {e:#}");
                return;
            }
        };
        if !alert.observe(reading.pct) {
            return;
        }
        tracing::warn!(
            "ring battery {}% is below {}%: notifying",
            reading.pct,
            alert.threshold()
        );
        let (title, body) = crate::battery::message(reading.pct);
        if let Err(e) = crate::battery::notify(&title, &body) {
            tracing::warn!("couldn't post the battery notification: {e:#}");
        }
    }
}

impl Ring {
    /// The outcome of a scheduled cycle that finished after `arrived`: one that was
    /// running when the command came in, or started while it waited for the lock.
    fn finished_since(&self, arrived: Instant) -> Option<&Outcome> {
        self.last_scheduled
            .as_ref()
            .filter(|(finished, _)| *finished >= arrived)
            .map(|(_, outcome)| outcome)
    }
}

async fn scheduled_loop(opts: &AgentOpts, ble: &RingLock) -> Result<()> {
    loop {
        let started = SystemTime::now();
        let outcome = tokio::select! {
            outcome = async {
                let mut ring = ble.lock().await;
                let outcome = cycle(opts).await;
                ring.check_battery(&opts.db);
                ring.last_scheduled = Some((Instant::now(), outcome.clone()));
                outcome
            } => outcome,
            _ = shutdown_signal() => {
                tracing::info!("agent stopping");
                return Ok(());
            }
        };
        if opts.once {
            return if outcome.ok {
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

/// What a cycle did: whether every step worked, and a one-line summary for the
/// dashboard when the cycle was a Sync command.
#[derive(Clone, Debug, PartialEq)]
struct Outcome {
    ok: bool,
    message: String,
}

/// One sync → push. Both steps always run (a failed sync still pushes anything a
/// previous cycle couldn't deliver).
async fn cycle(opts: &AgentOpts) -> Outcome {
    let mut ok = true;
    let mut parts = Vec::new();
    if opts.sync {
        let (db, name, key, stall) = (
            opts.db.clone(),
            opts.name.clone(),
            opts.key_file.clone(),
            opts.sync_timeout,
        );
        let res = tokio::task::spawn_blocking(move || {
            crate::sync_runner::run_sync(&db, &name, key.as_deref(), stall)
        })
        .await;
        match res {
            Ok(Ok(msg)) => {
                tracing::info!("sync: {msg}");
                parts.push(format!("Ring synced: {msg}"));
            }
            Ok(Err(e)) => {
                ok = false;
                tracing::warn!("sync failed: {e:#}");
                parts.push(format!("Sync failed: {e:#}"));
            }
            Err(e) => {
                ok = false;
                tracing::warn!("sync task failed: {e}");
                parts.push(format!("Sync failed: {e}"));
            }
        }
    }

    let token = match opts.token.read() {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!("push skipped: {e:#}");
            parts.push(format!("push skipped: {e:#}"));
            return Outcome {
                ok: false,
                message: parts.join("; "),
            };
        }
    };
    let (db, server) = (opts.db.clone(), opts.server.clone());
    match tokio::task::spawn_blocking(move || push_once(&db, &server, &token)).await {
        Ok(Ok(s)) => {
            tracing::info!(
                "push: {} new event(s), {} new reading(s), {} new clock anchor(s) across {} serial(s)",
                s.events_inserted,
                s.readings_inserted,
                s.phone_anchors_inserted,
                s.serials
            );
            parts.push(match s.events_inserted + s.readings_inserted {
                0 => "nothing new to upload".to_string(),
                n => format!("{n} new event(s) uploaded"),
            });
        }
        Ok(Err(e)) => {
            ok = false;
            tracing::warn!("push failed: {e:#}");
            parts.push(format!("push failed: {e:#}"));
        }
        Err(e) => {
            ok = false;
            tracing::warn!("push task failed: {e}");
            parts.push(format!("push failed: {e}"));
        }
    }
    Outcome {
        ok,
        message: parts.join("; "),
    }
}

// ── commands from the dashboard (remote mode) ────────────────────────────────

/// How long the server may hold one long-poll (it caps this at 25 s itself).
const POLL_WAIT_S: u64 = 25;

/// Long-poll the server for commands until the task is aborted. Quiet when the
/// server doesn't offer commands (local mode or an older server): it checks again
/// every 5 min. Connection failures are logged once, then again on recovery.
async fn command_loop(opts: Arc<AgentOpts>, ble: Arc<RingLock>) {
    let base = opts.server.trim_end_matches('/').to_string();
    let http = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(POLL_WAIT_S + 20))
        .build();
    let mut failing = false;
    let mut unsupported = false;
    loop {
        let token = match opts.token.read() {
            Ok(t) => t,
            Err(_) => {
                // the scheduled push reports this; just wait for a fixed token
                wait_until(SystemTime::now() + Duration::from_secs(60)).await;
                continue;
            }
        };
        let (h, b, t) = (http.clone(), base.clone(), token.clone());
        let polled = tokio::task::spawn_blocking(move || poll_command(&h, &b, &t)).await;
        let retry_in = match polled {
            Ok(Ok(next)) => {
                if failing || unsupported {
                    tracing::info!("connected to the server's command queue");
                }
                (failing, unsupported) = (false, false);
                if let Some(cmd) = next {
                    let id = cmd["id"].as_str().unwrap_or_default().to_string();
                    tracing::info!(%id, command = %cmd, "running a command from the dashboard");
                    let outcome = run_command(&opts, &ble, &cmd).await;
                    tracing::info!(%id, ok = outcome.ok, "{}", outcome.message);
                    let (h, b) = (http.clone(), base.clone());
                    let report = tokio::task::spawn_blocking(move || {
                        report_result(&h, &b, &token, &id, &outcome)
                    })
                    .await;
                    if let Ok(Err(e)) | Err(e) = report.map_err(anyhow::Error::from) {
                        tracing::warn!("couldn't report the command result: {e:#}");
                    }
                }
                None
            }
            Ok(Err(PollError::Unsupported)) => {
                if !unsupported {
                    tracing::info!(
                        "the server doesn't take commands (it isn't in remote mode); \
                         checking again every 5 min"
                    );
                    unsupported = true;
                }
                Some(Duration::from_secs(300))
            }
            Ok(Err(PollError::Other(e))) => {
                if !failing {
                    tracing::warn!("command poll failed: {e:#} (retrying every 30 s)");
                    failing = true;
                }
                Some(Duration::from_secs(30))
            }
            Err(e) => {
                tracing::warn!("command poll task failed: {e}");
                Some(Duration::from_secs(30))
            }
        };
        if let Some(d) = retry_in {
            wait_until(SystemTime::now() + d).await;
        }
    }
}

enum PollError {
    /// 404: the server has no command queue.
    Unsupported,
    Other(anyhow::Error),
}

/// One long-poll: `Some(command)` or `None` when the wait ended without one.
fn poll_command(http: &ureq::Agent, base: &str, token: &str) -> Result<Option<Value>, PollError> {
    let url = format!("{base}/api/agent/commands?wait={POLL_WAIT_S}");
    match http
        .get(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .call()
    {
        Ok(resp) if resp.status() == 204 => Ok(None),
        Ok(resp) => {
            let body = resp.into_string().map_err(|e| PollError::Other(e.into()))?;
            serde_json::from_str(&body)
                .map(Some)
                .map_err(|e| PollError::Other(anyhow!("bad command from server: {e}")))
        }
        Err(ureq::Error::Status(404, _)) => Err(PollError::Unsupported),
        Err(ureq::Error::Status(401, _)) => Err(PollError::Other(anyhow!(
            "401 Unauthorized: the ingest token is missing or wrong"
        ))),
        Err(e) => Err(PollError::Other(e.into())),
    }
}

fn report_result(
    http: &ureq::Agent,
    base: &str,
    token: &str,
    id: &str,
    outcome: &Outcome,
) -> Result<()> {
    let url = format!("{base}/api/agent/commands/{id}/result");
    let body = json!({ "ok": outcome.ok, "message": outcome.message }).to_string();
    http.post(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .send_string(&body)
        .map_err(|e| anyhow!("POST {url}: {e}"))?;
    Ok(())
}

/// Run one command under the Bluetooth lock (after any scheduled cycle finishes).
async fn run_command(opts: &AgentOpts, ble: &RingLock, cmd: &Value) -> Outcome {
    let fail = |message: String| Outcome { ok: false, message };
    match cmd["kind"].as_str() {
        Some("sync") => {
            let arrived = Instant::now();
            let mut ring = ble.lock().await;
            // A scheduled sync was already under way (or began while this waited):
            // its result is as fresh as a second sync would be, so report it rather
            // than holding the ring for another full sync.
            if let Some(outcome) = ring.finished_since(arrived) {
                tracing::info!("sync command joined the scheduled sync that was in progress");
                return joined(outcome);
            }
            let outcome = cycle(opts).await;
            ring.check_battery(&opts.db);
            outcome
        }
        Some("feature") => {
            let feature = cmd["feature"].as_str().unwrap_or("").to_string();
            let mode = cmd["mode"].as_str().unwrap_or("").to_string();
            // checked here too: the agent never trusts the server with the ring
            if let Err(e) = crate::sync_runner::check_feature(&feature, &mode) {
                return fail(e.to_string());
            }
            if !opts.sync {
                return fail(
                    "The Mac agent runs with --no-sync, so it can't reach the ring.".into(),
                );
            }
            let _ring = ble.lock().await;
            let (db, name, key) = (opts.db.clone(), opts.name.clone(), opts.key_file.clone());
            let res = tokio::task::spawn_blocking(move || {
                crate::sync_runner::run_feature(&db, &name, key.as_deref(), &feature, &mode)
            })
            .await;
            match res {
                Ok(Ok(message)) => Outcome { ok: true, message },
                Ok(Err(e)) => fail(format!("{e:#}")),
                Err(e) => fail(e.to_string()),
            }
        }
        other => fail(format!(
            "This agent doesn't know the command {other:?}; upgrade `oura` on the Mac."
        )),
    }
}

/// A Sync command's result when it reused the scheduled cycle's.
fn joined(outcome: &Outcome) -> Outcome {
    Outcome {
        ok: outcome.ok,
        message: format!("A scheduled sync was already running. {}", outcome.message),
    }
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
    fn a_sync_command_reuses_only_a_scheduled_cycle_that_finished_after_it_arrived() {
        let outcome = Outcome {
            ok: false,
            message: "Sync failed: timed out".into(),
        };
        let before = Instant::now();
        let mut ring = Ring::default();
        assert_eq!(ring.finished_since(before), None);

        ring.last_scheduled = Some((Instant::now(), outcome.clone()));
        assert_eq!(ring.finished_since(before), Some(&outcome));

        // a cycle that finished before the command arrived is stale: sync again
        let later = Instant::now() + Duration::from_millis(1);
        assert_eq!(ring.finished_since(later), None);

        let j = joined(&outcome);
        assert!(!j.ok);
        assert!(j
            .message
            .starts_with("A scheduled sync was already running."));
        assert!(j.message.ends_with("Sync failed: timed out"));
    }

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

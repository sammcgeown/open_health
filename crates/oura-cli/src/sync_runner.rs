//! Run `oura sync` as a child process of this same binary. Shared by the dashboard's
//! Sync button and `oura agent`: the child reuses all the BLE + cursor logic, and a
//! crash or hang in the Bluetooth stack can't take the caller down with it.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};

/// How long one sync attempt may take before it is killed. A first sync of a ring
/// with weeks of history takes a few minutes; anything far beyond that is a wedged
/// BLE connection. Killing it is safe: the cursor only advances once a drain has
/// been committed, and re-received events are deduplicated.
pub const SYNC_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Drain the ring into `db`. Returns the last stdout line on success.
///
/// BLE scanning on macOS is flaky: the ring advertises only periodically (and not at
/// all for a few seconds after a disconnect), so a single short scan often misses a
/// ring that is right there. We use a longer scan window and retry the transient
/// "no matching ring" miss a couple of times before giving up.
pub fn run_sync(
    db: &Path,
    name: &str,
    key_file: Option<&Path>,
    timeout: Duration,
) -> Result<String> {
    let exe = std::env::current_exe().context("locating oura binary")?;
    let mut last = String::from("sync failed");
    for attempt in 0..3 {
        let mut c = Command::new(&exe);
        c.arg("--db")
            .arg(db)
            .arg("--name")
            .arg(name)
            .arg("--scan-timeout")
            .arg("40"); // global flag; wider than the 25 s default
        if let Some(k) = key_file {
            c.arg("--key-file").arg(k);
        }
        c.arg("sync");
        let out = output_with_timeout(c, timeout)?;
        if out.status.success() {
            return Ok(summary_line(&String::from_utf8_lossy(&out.stdout)));
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        last = stderr
            .lines()
            .last()
            .unwrap_or("sync failed")
            .trim()
            .to_string();
        // only a scan miss is worth retrying; a real error (auth, etc.) is not
        let transient = {
            let l = last.to_lowercase();
            l.contains("no matching")
                || l.contains("not found")
                || l.contains("no device")
                || l.contains("timed out")
                || l.contains("timeout")
        };
        if !transient || attempt == 2 {
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    Err(anyhow!("{last}"))
}

/// The useful line of `oura sync` output: its own `Done: N events received, …`
/// summary, else the last line that isn't a log record (the Bluetooth stack logs
/// after the summary, e.g. "Event receiver died, breaking out of …").
fn summary_line(stdout: &str) -> String {
    let is_log = |l: &str| {
        l.as_bytes().first().is_some_and(u8::is_ascii_digit)
            && [" TRACE ", " DEBUG ", " INFO ", " WARN ", " ERROR "]
                .iter()
                .any(|lvl| l.contains(lvl))
    };
    let lines = || stdout.lines().rev().map(str::trim);
    lines()
        .find_map(|l| l.strip_prefix("Done:").map(str::trim))
        .or_else(|| lines().find(|l| !l.is_empty() && !is_log(l)))
        .unwrap_or("synced")
        .to_string()
}

/// `Command::output`, but the child is killed after `timeout`. Output is collected
/// on threads so a chatty child can't block on a full pipe while we wait.
fn output_with_timeout(mut c: Command, timeout: Duration) -> Result<std::process::Output> {
    let mut child = c
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running `oura sync`")?;
    let read = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out_h = read(child.stdout.take().map(|p| Box::new(p) as _));
    let err_h = read(child.stderr.take().map(|p| Box::new(p) as _));

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(anyhow!(
                "sync timed out after {} s and was stopped",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    Ok(std::process::Output {
        status,
        stdout: out_h.join().unwrap_or_default(),
        stderr: err_h.join().unwrap_or_default(),
    })
}

/// The ring features the dashboard may toggle. Checked by the dashboard before it
/// queues a remote command, and again by the agent before it touches the ring.
pub const FEATURES: &[&str] = &[
    "daytime_hr",
    "spo2",
    "exercise_hr",
    "real_steps",
    "cva_ppg",
    "ambient",
    "resting_hr",
];

/// `feature` must be whitelisted and `mode` off|automatic.
pub fn check_feature(feature: &str, mode: &str) -> Result<()> {
    if !FEATURES.contains(&feature) {
        return Err(anyhow!("unknown feature"));
    }
    if mode != "off" && mode != "automatic" {
        return Err(anyhow!("invalid mode"));
    }
    Ok(())
}

/// Toggle an on-ring feature via our `feature-mode` subcommand (BLE, auth-gated).
/// `feature` is whitelisted; `mode` is off|automatic. Writing a feature mode REQUIRES
/// the auth key, so we fail early (with a clear message) if the dashboard was launched
/// without `--key-file`. Scan misses retry; the ring's "already in that mode" rejection
/// (result `0x20`) is reported as a no-op success rather than an error.
pub fn run_feature(
    db: &Path,
    name: &str,
    key_file: Option<&Path>,
    feature: &str,
    mode: &str,
) -> Result<String> {
    check_feature(feature, mode)?;
    let key_file = key_file.ok_or_else(|| {
        anyhow!("can't change ring features: the dashboard was started without --key-file (auth key needed to write feature modes)")
    })?;
    let exe = std::env::current_exe().context("locating oura binary")?;
    let on = if mode == "off" { "off" } else { "on" };
    let mut last = String::from("toggle failed");
    for attempt in 0..3 {
        let mut c = Command::new(&exe);
        c.arg("--db")
            .arg(db)
            .arg("--name")
            .arg(name)
            .arg("--scan-timeout")
            .arg("40")
            .arg("--key-file")
            .arg(key_file)
            .arg("feature-mode")
            .arg(feature)
            .arg("--mode")
            .arg(mode);
        let out = c.output().context("running `oura feature-mode`")?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        // 0 = off, 1 = automatic — keep feature_modes.json in step with the toggle so
        // the dashboard shows the new state on the next reload, not only after a sync.
        let mode_int = if mode == "off" { 0 } else { 1 };
        if stdout.contains("SUCCESS") {
            oura_summary::write_feature_mode(db, feature, mode_int);
            return Ok(format!("{feature} turned {on}"));
        }
        if stdout.contains("result 0x20") {
            // ring refuses to set a mode it's already in → it's already in that state
            oura_summary::write_feature_mode(db, feature, mode_int);
            return Ok(format!("{feature} is already {on} (no change needed)"));
        }
        last = stdout
            .lines()
            .chain(stderr.lines())
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("toggle failed")
            .trim()
            .to_string();
        let transient = {
            let l = last.to_lowercase();
            l.contains("no matching")
                || l.contains("not found")
                || l.contains("no device")
                || l.contains("timed out")
                || l.contains("timeout")
        };
        if !transient || attempt == 2 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    Err(anyhow!("{last}"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn timeout_kills_a_hung_child() {
        let mut c = Command::new("sleep");
        c.arg("30");
        let t = Instant::now();
        let err = output_with_timeout(c, Duration::from_millis(300)).unwrap_err();
        assert!(err.to_string().contains("timed out"));
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn output_is_collected() {
        let mut c = Command::new("sh");
        c.args(["-c", "echo out; echo err >&2"]);
        let out = output_with_timeout(c, Duration::from_secs(10)).unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "out\n");
        assert_eq!(String::from_utf8_lossy(&out.stderr), "err\n");
    }

    #[test]
    fn sync_summary_skips_trailing_log_lines() {
        let out = "Syncing events for X from cursor 1 ...\n\
                   Done: 120 events received, 118 new rows, next cursor 9.\n\
                   2026-12-08T11:26:06.248278Z  INFO Event receiver died, breaking out.\n";
        assert_eq!(
            summary_line(out),
            "120 events received, 118 new rows, next cursor 9."
        );
        assert_eq!(
            summary_line("hello\n2026-12-08T11:26:06Z  WARN x\n"),
            "hello"
        );
        assert_eq!(summary_line(""), "synced");
    }
}

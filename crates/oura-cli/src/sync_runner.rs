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
            let stdout = String::from_utf8_lossy(&out.stdout);
            return Ok(stdout.lines().last().unwrap_or("synced").trim().to_string());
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
}
